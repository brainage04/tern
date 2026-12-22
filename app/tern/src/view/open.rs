//! `tern open` from the programs this window runs itself (a headless session, a
//! window without its daemon), and from its daemons' panes, relayed by the
//! daemon; see [`crate::daemon::open`].
//!
//! The window opens the files as its own open would, plugins' routes first
//! ([`file::open_from`]) and, for
//! `--wait`, answers again once every block closed, telling the command about
//! unsaved changes on the way (so a window closing mid-wait still says whether
//! they were discarded).
//!
//! `tern download` and `tern upload` in a remote host's pane come the same
//! way and go to [`super::transfer`], which answers once the files are in
//! place; the files of this machine's own panes are here already.

use stencil_i18n::tr;
use stencil_ui::NodeId;

use super::{
	Tern, file,
	reactive::{self, Change, Phase, Reaction},
	services::Capability,
};
use crate::{
	daemon::open::{Incoming, Place, Placing, Replier, Reply, Request, Transfer, Watch},
	plugins::Origin,
	session::{
		Pane,
		file::{FileRef, Focus, Open, Where},
		hosts::{self, HostId},
	},
};

/// The `tern open --wait` commands waiting on this window.
#[derive(Default)]
pub struct Opens {
	/// Each command's blocks.
	waits: Vec<Wait>,
}

/// One `tern open --wait`.
struct Wait {
	/// Its connection.
	reply:     Replier,
	/// The blocks still open.
	watches:   Vec<Watch>,
	/// One had unsaved changes, as last told.
	dirty:     bool,
	/// One closed with its changes discarded.
	discarded: bool,
}

/// The installer the shell calls once, after the mounts and before the
/// first frame: the reaction that follows the blocks `tern open --wait`
/// waits on, and the subscription that opens what an Open wake asks for.
pub(in crate::view) fn install(app: &mut Tern) {
	let owner = app.ui.body();
	reactive::install::<OpenView>(&mut app.ui, owner, ());
	app.subscribe(owner, &[Capability::Open], poll);
}

/// The body's render-phase view ([`sync`]): it mounts nothing itself, and
/// the commands it answers hang off the panes.
struct OpenView;

impl Reaction for OpenView {
	type Props = ();

	const PHASE: Phase = Phase::Dialogs;

	fn react(app: &mut Tern, _owner: NodeId, _props: &(), _change: Change) {
		sync(app);
	}
}

/// Opens what `tern open` asked since the last call (on the window's
/// wake): through this window's socket, then relayed by its daemons.
pub fn poll(app: &mut Tern) {
	let own = app
		.session
		.take_opens()
		.into_iter()
		.map(|i| (hosts::LOCAL, i));
	let relayed = app.session.out.take_relayed_opens();
	for (host, incoming) in own.chain(relayed).collect::<Vec<_>>() {
		answer(app, host, incoming);
	}
}

/// Answers one `tern open` from a pane of host `host`: the blocks it
/// opened (none for files a plugin's route handled), then with `--wait`
/// their closing; or why nothing opened.
fn answer(app: &mut Tern, host: HostId, Incoming { request, mut reply }: Incoming) {
	if let Some(transfer) = request.transfer {
		start_transfer(app, host, transfer, reply);
		return;
	}
	let watches = match open(app, &request, host) {
		Ok(watches) => watches,
		Err(error) => {
			tracing::warn!(error = %error, "cannot open requested files");
			reply.send(&Reply::Failed { error });
			return;
		},
	};
	// A preview or `--no-focus` leaves the focus where it is, and another
	// machine's token means nothing to this one's compositor. With no block
	// shown, a route took the files: whether a URL it chose opened in this
	// window or in the browser is not known here, so the window stays where it
	// is.
	if let Some(token) = request.activation_token
		&& request.place.place() != Place::Preview
		&& !request.place.no_focus()
		&& !watches.is_empty()
		&& hosts::on_this_machine(host)
	{
		// A hidden quick terminal shows by its own means, keyboard included.
		#[cfg(target_os = "linux")]
		super::quick::reveal(app);
		app.system.activate_app_with_token(token);
	}
	let blocks = watches.iter().map(|w| w.block).collect();
	if !reply.send(&Reply::Opened { blocks }) || !request.wait {
		return;
	}
	// Routes took every file: no block to wait on.
	if watches.is_empty() {
		reply.send(&Reply::Closed { discarded: false });
		return;
	}
	app.opens
		.waits
		.push(Wait { reply, watches, dirty: false, discarded: false });
}

/// Starts `tern download` or `tern upload` from a pane of host `host`;
/// `reply` hears where the files went, or why not.
fn start_transfer(app: &mut Tern, host: HostId, transfer: Transfer, mut reply: Replier) {
	if hosts::on_this_machine(host) {
		let error = tr!(
			"stage.open.the_pane_s_files_are_on_already",
			hosts_this_machine = hosts::this_machine().as_ref(),
		);
		reply.send(&Reply::Failed { error });
		return;
	}
	#[cfg(hosts)]
	match transfer {
		Transfer::Download { files } => super::transfer::download(app, host, files, Some(reply)),
		Transfer::Upload { dir } => super::transfer::pick_upload(app, host, dir, Some(reply)),
	}
	#[cfg(not(hosts))]
	{
		let _ = (app, transfer);
		let error = tr!("stage.open.tern_on_a_phone_or_tablet_can").into_owned();
		reply.send(&Reply::Failed { error });
	}
}

/// Opens `request`'s files on host `host`: the first beside the pane that
/// asked (a file already open is focused instead, unless a split or tab is
/// asked for), the rest stacked after it; the first takes focus unless it
/// is a preview or the request says `--no-focus`. A plugin route may open a
/// plugin block instead, or handle a file itself (no block shows it then). The
/// blocks, each with its file.
fn open(app: &mut Tern, request: &Request, host: HostId) -> Result<Vec<Watch>, String> {
	let _span = tracing::debug_span!("open_request", count = request.files.len()).entered();
	if let Some(why) = &request.crash {
		let pane = request
			.pane
			.ok_or_else(|| tr!("stage.open.crash_pane_needs_a_pane").into_owned())?;
		super::stage::crash_pane(app, pane, why)?;
		// It shows no file; `tern debug crash-pane` never waits.
		return Ok(vec![Watch::new(pane, "")]);
	}
	// `tern db`: a database with its command-line startup.
	if let Some(db) = &request.database {
		if let Some(beside) = request.pane.filter(|&p| app.session.pane(p).is_some()) {
			app.session.focus(beside);
		}
		let how = match request.place.place() {
			Place::Tab => Where::Tab,
			Place::Down => Where::Below,
			Place::Right => Where::Beside,
			Place::Default | Place::Preview => Where::Default,
		};
		return super::sqlite::open_with(
			app,
			std::path::Path::new(&db.path),
			db.read_only,
			Some(db.startup.clone()),
			how,
		)
		.map(|id| vec![Watch::new(id, &db.path)])
		.ok_or_else(|| {
			tr!(
				"stage.open.cannot_open_in_a_sqlite_block",
				db_path = stencil_i18n::Arg::display(&db.path),
			)
		});
	}
	let (place, no_focus) = (request.place.place(), request.place.no_focus());
	if place == Place::Preview && request.files.len() > 1 {
		return Err(tr!("stage.open.a_preview_shows_one_file").into_owned());
	}
	let near = request.pane.filter(|&p| app.session.pane(p).is_some());
	// A preview keeps the focus where the user has it: the asking pane is
	// focused only to place the block beside it, in its own tab and session.
	// `--no-focus` places its blocks without focusing anything.
	let kept = (place == Place::Preview && !no_focus)
		.then(|| app.session.focus_id())
		.flatten();
	let mut blocks: Vec<Watch> = Vec::with_capacity(request.files.len());
	for target in &request.files {
		let file = FileRef { host, path: target.path.clone().into() };
		let how = match (place, blocks.len()) {
			(Place::Preview, _) => Where::Preview,
			(Place::Default, _) if !app.session.blocks_showing(&file).is_empty() => Where::Default,
			(Place::Tab, 0) => Where::Tab,
			(Place::Down, 0) => Where::Below,
			(Place::Default | Place::Right, 0) | (Place::Down, _) => Where::Beside,
			_ => Where::Below,
		};
		// Beside the pane that asked, then after the block before.
		let beside = blocks.last().map(|w| w.block).or(near);
		let focus = if no_focus {
			Focus::Keep(beside)
		} else {
			if let Some(beside) = beside {
				app.session.focus(beside);
			}
			Focus::Take
		};
		let open = Open { file, line: target.line, col: target.col, how };
		match file::open_from_with(app, open, Origin::Cli, focus) {
			file::Opened::Block(id) => blocks.push(Watch::new(id, &target.path)),
			// A plugin's route took it: nothing more for Tern to open.
			file::Opened::Routed => {},
			file::Opened::Failed => {
				return Err(tr!(
					"stage.open.cannot_open_in_a_file_block",
					target_path = stencil_i18n::Arg::display(&target.path),
				));
			},
		}
	}
	if no_focus {
		return Ok(blocks);
	}
	if place != Place::Preview
		&& let Some(first) = blocks.first()
	{
		app.session.focus(first.block);
		app.render();
	} else if let Some(kept) = kept
		&& app.session.focus_id() != Some(kept)
	{
		app.session.focus(kept);
		app.render();
	}
	Ok(blocks)
}

/// Follows the blocks waited on (each render): says when one turns dirty
/// or clean, and answers once all closed. A command that went away is
/// forgotten.
pub fn sync(app: &mut Tern) {
	let Tern { opens, session, .. } = app;
	opens.waits.retain_mut(|wait| {
		let discarded = &mut wait.discarded;
		wait.watches.retain_mut(|w| {
			let pane = session.pane(w.block);
			// A plugin block a route opened instead is waited on until it
			// closes.
			if pane.is_some_and(|p| p.plugin.is_some()) {
				return true;
			}
			let shown = pane.and_then(Pane::file).filter(|b| w.shows(&b.file.path));
			if let Some(block) = shown {
				w.saw(block.dirty);
				true
			} else {
				*discarded |= w.discarded();
				false
			}
		});
		if wait.watches.is_empty() {
			wait
				.reply
				.send(&Reply::Closed { discarded: wait.discarded });
			return false;
		}
		let dirty = wait.watches.iter().any(Watch::dirty);
		if dirty == wait.dirty {
			return true;
		}
		wait.dirty = dirty;
		wait.reply.send(&Reply::Dirty { dirty })
	});
}

#[cfg(test)]
mod tests {
	use std::{
		io,
		path::PathBuf,
		time::{Duration, Instant},
	};

	use super::*;
	use crate::{
		daemon::open::{self as cli, Database, Listener, Opened, Target},
		session::Session,
		settings::Settings,
	};

	/// The reporter's route: `tern open` of a `…route-test` file is the
	/// plugin's alone.
	const ROUTE: &str = r#"
		local tern = require("tern")
		tern.route.open(function(req)
			if req.origin == "cli" and string.find(req.path, "route%-test$") then
				return { handled = true }
			end
			if req.origin == "cli" and string.find(req.path, "url%-test$") then
				return { url = "https://example.invalid/" }
			end
			if req.origin == "cli" and string.find(req.path, "over%-test$") then
				return { path = (req.path:gsub("over%-test$", "plain.txt")), how = "over" }
			end
			if req.origin == "cli" and string.find(req.path, "replace%-test$") then
				return { path = (req.path:gsub("replace%-test$", "page.html")), how = "replace" }
			end
			if req.origin == "cli" and string.find(req.path, "glimpse%-test$") then
				return { path = (req.path:gsub("glimpse%-test$", "plain.txt")), how = "glimpse" }
			end
			return nil
		end)
	"#;

	/// A window with the route, its two files (one the route takes), and
	/// the directories holding them.
	fn window() -> (Tern, PathBuf, PathBuf, [tempfile::TempDir; 2]) {
		let files = tempfile::tempdir().expect("tmp");
		let plugin = tempfile::tempdir().expect("tmp");
		let settings = Settings { shell: String::from("/bin/sh"), ..Settings::default() };
		let mut app = Tern::new(Session::new(settings, files.path().to_path_buf(), true));
		app.ui.set_viewport(1280.0, 800.0, 1.0);
		app.render();
		crate::plugins::load_entry(&mut app, plugin.path(), "router", ROUTE);
		// Opens resolve this machine's paths to canonical ones (macOS's
		// `/var` is `/private/var`).
		let dir = files.path().canonicalize().expect("dir");
		let (routed, plain) = (dir.join("route-test"), dir.join("plain.txt"));
		std::fs::write(&routed, "hi\n").expect("write");
		std::fs::write(&plain, "plain\n").expect("write");
		(app, routed, plain, [files, plugin])
	}

	/// `tern open` of `paths` through the window's own socket, as the
	/// command runs it, the window answering; what the command gets.
	fn tern_open(app: &mut Tern, paths: &[&PathBuf], wait: bool) -> io::Result<Opened> {
		send(app, request(paths, wait))
	}

	/// The request `tern open` makes for `paths`, without a token.
	fn request(paths: &[&PathBuf], wait: bool) -> Request {
		Request {
			files: paths
				.iter()
				.map(|p| Target { path: p.to_string_lossy().into_owned(), line: None, col: None })
				.collect(),
			place: Placing::default(),
			pane: None,
			wait,
			database: None,
			crash: None,
			transfer: None,
			activation_token: None,
		}
	}

	/// Sends `request` through the window's own socket, the window answering.
	fn send(app: &mut Tern, request: Request) -> io::Result<Opened> {
		let listener = Listener::start(stencil_thread::Wake::Noop).expect("listener");
		let socket = listener.socket().to_path_buf();
		let command = stencil_thread::Builder::new("test-tern-open", stencil_thread::Qos::User)
			.spawn(move || cli::in_window(&socket, &request))
			.expect("spawn");
		let deadline = Instant::now() + Duration::from_secs(10);
		loop {
			let taken = listener.take();
			if !taken.is_empty() {
				for incoming in taken {
					answer(app, hosts::LOCAL, incoming);
				}
				break;
			}
			assert!(Instant::now() < deadline, "the request reaches the window");
			std::thread::sleep(Duration::from_millis(5));
		}
		command.join().expect("the command")
	}

	/// A `tern open` a plugin's route handles opens nothing more and
	/// succeeds (the command exits 0); with other files those still open,
	/// and `--wait` on routed files alone returns at once.
	#[test]
	fn a_cli_open_a_route_handled_succeeds_and_opens_nothing_more() {
		let (mut app, routed, plain, _dirs) = window();

		let opened = tern_open(&mut app, &[&routed], false).expect("a handled open succeeds");
		assert_eq!(opened, Opened { blocks: Vec::new(), discarded: false });
		assert!(
			app.session
				.blocks_showing(&FileRef::local(&routed))
				.is_empty(),
			"the built-in open did not run for the handled file"
		);

		let opened = tern_open(&mut app, &[&routed, &plain], false).expect("a mixed open succeeds");
		assert_eq!(opened.blocks.len(), 1, "only the unhandled file opened");
		assert_eq!(app.session.blocks_showing(&FileRef::local(&plain)), opened.blocks);
		assert!(
			app.session
				.blocks_showing(&FileRef::local(&routed))
				.is_empty()
		);

		let waited = tern_open(&mut app, &[&routed], true).expect("a handled --wait returns");
		assert_eq!(waited, Opened { blocks: Vec::new(), discarded: false });
	}

	/// Which activations the window asked the system for, each by whether it
	/// carried a launcher's token.
	fn activations(app: &Tern) -> Vec<bool> {
		app.system.json()["log"]
			.as_array()
			.expect("a log")
			.iter()
			.filter(|entry| entry["op"] == "activate-app")
			.map(|entry| entry["token"] == true)
			.collect()
	}

	/// The window raises itself only for an open that carries a token and
	/// showed a file: never without one, for a preview or
	/// `--no-focus`, or when nothing opened, and a failed open leaves no token
	/// for a later one.
	#[test]
	fn only_an_open_with_a_token_that_shows_a_file_raises_the_window() {
		let (mut app, _routed, plain, [files, _plugin]) = window();
		let with_token = |request: Request| Request {
			activation_token: Some(String::from("launcher-token")),
			..request
		};

		let broken = Database {
			path: files
				.path()
				.join("missing.sqbpro")
				.to_string_lossy()
				.into_owned(),
			..Database::default()
		};
		let failed = Request { database: Some(broken), ..request(&[], false) };
		send(&mut app, with_token(failed)).expect_err("nothing to open");
		tern_open(&mut app, &[&plain], false).expect("opens");
		let preview = Request { place: Placing::Plain(Place::Preview), ..request(&[&plain], false) };
		send(&mut app, with_token(preview)).expect("previews");
		let unfocused =
			Request { place: Placing::new(Place::Default, true), ..request(&[&plain], false) };
		send(&mut app, with_token(unfocused)).expect("opens");
		assert_eq!(activations(&app), Vec::<bool>::new());

		send(&mut app, with_token(request(&[&plain], false))).expect("opens");
		assert_eq!(activations(&app), [true]);
	}

	/// The request the command sends for `paths`, decoded from JSON (`extra`
	/// holds the fields under test).
	fn request_of(paths: &[&PathBuf], extra: serde_json::Value) -> Request {
		let files: Vec<_> = paths
			.iter()
			.map(|p| serde_json::json!({ "path": p.to_string_lossy() }))
			.collect();
		let mut request = serde_json::json!({ "files": files, "pane": null });
		request
			.as_object_mut()
			.expect("an object")
			.extend(extra.as_object().expect("an object").clone());
		serde_json::from_value(request).expect("a request")
	}

	/// `open` of `paths` on this machine, the blocks it answers with.
	fn opened_by(app: &mut Tern, paths: &[&PathBuf], extra: serde_json::Value) -> Vec<u64> {
		open(app, &request_of(paths, extra), hosts::LOCAL)
			.expect("opened")
			.iter()
			.map(|w| w.block)
			.collect()
	}

	/// What an open that takes no focus leaves alone.
	#[derive(Debug, PartialEq)]
	struct Kept {
		shown:    Option<u64>,
		focus:    Option<u64>,
		summoned: Vec<u64>,
		/// Each tab's focused block.
		tabs:     Vec<(u64, u64)>,
	}

	fn kept(app: &Tern) -> Kept {
		Kept {
			shown:    app.session.tab().map(|t| t.id),
			focus:    app.session.focus_id(),
			summoned: app.session.summoned().to_vec(),
			tabs:     app.session.tabs.iter().map(|t| (t.id, t.focus)).collect(),
		}
	}

	/// `app` still holds what `before` held, new tabs aside.
	fn assert_kept(app: &Tern, before: &Kept) {
		let after = kept(app);
		assert_eq!(after.shown, before.shown, "the same tab shows");
		assert_eq!(after.focus, before.focus, "the focus stayed");
		assert_eq!(after.summoned, before.summoned, "the summoned panes stayed");
		for tab in &before.tabs {
			assert!(after.tabs.contains(tab), "tab {} kept its focused block {}", tab.0, tab.1);
		}
	}

	/// `--no-focus` opens the file where its placement says but leaves the
	/// tab shown and every tab's focused block as they were, also when the
	/// request comes from a pane of a tab that is not shown; without it the
	/// new block takes the focus.
	#[test]
	fn a_no_focus_open_leaves_the_focus_where_it_was() {
		let (mut app, _routed, plain, _dirs) = window();
		let other = plain.with_file_name("other.txt");
		std::fs::write(&other, "other\n").expect("write");
		let before = kept(&app);

		let tab =
			opened_by(&mut app, &[&plain], serde_json::json!({ "place": { "no_focus": "tab" } }));
		assert_eq!(tab.len(), 1, "one block opened");
		assert_eq!(app.session.blocks_showing(&FileRef::local(&plain)), tab, "the file opened");
		assert_eq!(app.session.tabs.len(), before.tabs.len() + 1, "in a tab of its own");
		assert_kept(&app, &before);

		// From a pane of the tab that is not shown: its focused block stays too.
		let background = kept(&app);
		let split = opened_by(
			&mut app,
			&[&other],
			serde_json::json!({ "place": { "no_focus": "right" }, "pane": tab[0] }),
		);
		assert_eq!(split.len(), 1, "one block opened");
		assert_eq!(app.session.blocks_showing(&FileRef::local(&other)), split, "the file opened");
		assert_eq!(kept(&app), background, "no tab changed its shown or focused block");

		let third = plain.with_file_name("third.txt");
		std::fs::write(&third, "third\n").expect("write");
		let focused = opened_by(&mut app, &[&third], serde_json::json!({ "place": "tab" }));
		assert_eq!(app.session.focus_id(), focused.first().copied(), "a plain open takes the focus");
	}

	/// Three tabs: A shown, B asking, C holding the file in a block it does
	/// not have focused. Reopening it from B moves no tab's focus and shows
	/// no other tab, where without `--no-focus` the open reveals it in C.
	#[test]
	fn a_no_focus_open_of_an_unfocused_block_in_a_third_tab_leaves_every_tabs_focus() {
		let (mut app, _routed, plain, _dirs) = window();
		let other = plain.with_file_name("other.txt");
		let third = plain.with_file_name("third.txt");
		std::fs::write(&other, "other\n").expect("write");
		std::fs::write(&third, "third\n").expect("write");
		let asking =
			opened_by(&mut app, &[&plain], serde_json::json!({ "place": { "no_focus": "tab" } }));
		let holding =
			opened_by(&mut app, &[&other], serde_json::json!({ "place": { "no_focus": "tab" } }));
		let unfocused = opened_by(
			&mut app,
			&[&third],
			serde_json::json!({ "place": { "no_focus": "right" }, "pane": holding[0] }),
		);
		let [shown, asked, held] = [
			app.session.tab().map(|t| t.id).expect("a tab"),
			app.session
				.tab_of(asking[0])
				.map(|at| app.session.tabs[at].id)
				.expect("a tab"),
			app.session
				.tab_of(holding[0])
				.map(|at| app.session.tabs[at].id)
				.expect("a tab"),
		];
		assert!(shown != asked && asked != held && shown != held, "three tabs");
		let held_at = app.session.tab_of(holding[0]).expect("a tab");
		assert!(app.session.tabs[held_at].holds(unfocused[0]), "beside the first block there");
		assert_eq!(app.session.tabs[held_at].focus, holding[0], "which has the focus");
		let before = kept(&app);

		let again = opened_by(
			&mut app,
			&[&third],
			serde_json::json!({ "place": { "no_focus": "default" }, "pane": asking[0] }),
		);
		assert_eq!(again, unfocused, "the block showing it is the one reported");
		assert_kept(&app, &before);
		assert_eq!(kept(&app).tabs, before.tabs, "no tab's focused block moved");

		let revealed = opened_by(&mut app, &[&third], serde_json::json!({ "pane": asking[0] }));
		assert_eq!(revealed, unfocused);
		assert_eq!(app.session.focus_id(), Some(unfocused[0]), "a plain open reveals it");
	}

	/// A plugin route that sends a `--no-focus` open to a URL, over the focused
	/// pane or in its place fails it and changes nothing, also when a block
	/// already shows the file. One that redirects to a
	/// glimpse shows it over the tab shown.
	#[test]
	fn a_no_focus_open_follows_a_plugin_route_without_taking_the_focus() {
		let (mut app, _routed, plain, _dirs) = window();
		let url = plain.with_file_name("url-test");
		let glimpse = plain.with_file_name("glimpse-test");
		let over = plain.with_file_name("over-test");
		std::fs::write(&url, "url\n").expect("write");
		std::fs::write(&over, "over\n").expect("write");
		std::fs::write(&glimpse, "glimpse\n").expect("write");
		let page = plain.with_file_name("page.html");
		let replace = plain.with_file_name("replace-test");
		std::fs::write(&page, "<p>page</p>\n").expect("write");
		std::fs::write(&replace, "replace\n").expect("write");
		opened_by(&mut app, &[&page], serde_json::json!({ "place": { "no_focus": "tab" } }));
		let before = kept(&app);
		let panes = app.session.panes.len();

		for refused in [&url, &over, &replace] {
			let request =
				request_of(&[refused], serde_json::json!({ "place": { "no_focus": "default" } }));
			assert!(open(&mut app, &request, hosts::LOCAL).is_err(), "it would act on the focus");
			assert_eq!(kept(&app), before);
			assert_eq!(app.session.panes.len(), panes, "nothing opened");
		}

		for place in ["default", "preview"] {
			let shown =
				opened_by(&mut app, &[&glimpse], serde_json::json!({ "place": { "no_focus": place } }));
			assert_eq!(shown.len(), 1, "one block opened");
			assert_eq!(app.session.glimpse().map(|g| g.pane), Some(shown[0]), "as a glimpse");
			assert_eq!(app.session.blocks_showing(&FileRef::local(&plain)), shown);
			assert_kept(&app, &before);
		}
	}

	/// An agent blocked on a question in a tab that is not shown comes to the
	/// middle; it keeps the keys and its place in the stack through every
	/// kind of `--no-focus` open it asks for.
	#[test]
	fn a_no_focus_open_keeps_a_summoned_pane_from_a_background_tab() {
		const BLOCKED: &[u8] = b"\x1b]7501;state=blocked:app=omp:msg=QWxsb3cgZWRpdD8=\x07";
		let dir = tempfile::tempdir().expect("tmp");
		let plain = dir.path().canonicalize().expect("dir").join("plain.txt");
		let other = plain.with_file_name("other.txt");
		let third = plain.with_file_name("third.txt");
		for path in [&plain, &other, &third] {
			std::fs::write(path, "text\n").expect("write");
		}
		let mut settings = Settings { shell: String::from("/bin/sh"), ..Settings::default() };
		settings.agents.summon_needs_attention = true;
		let mut app = Tern::new(Session::new(settings, dir.path().to_path_buf(), true));
		app.session.set_wake(stencil_thread::Wake::Noop);
		app.ui.set_viewport(1280.0, 800.0, 1.0);
		let asking = app.session.focus_id().expect("a pane");
		let feed = stencil_term::Inbox::new();
		let term = stencil_term::Terminal::remote(
			stencil_term::Screen::new(80, 24),
			crate::session::tests::Played,
			&feed,
		);
		app.session.pane_mut(asking).expect("a pane").term = Some(term);
		app.session.new_tab();
		app.render();
		feed.push(BLOCKED);
		app.session.poll();
		app.render();
		assert!(!app.session.tab().expect("a tab").holds(asking), "it is in a tab not shown");
		let before = kept(&app);
		assert_eq!(before.summoned, [asking], "the waiting agent is summoned");
		assert_eq!(before.focus, Some(asking), "the summoned pane has the keys");

		let beside = opened_by(
			&mut app,
			&[&other],
			serde_json::json!({ "place": { "no_focus": "right" }, "pane": asking }),
		);
		assert_kept(&app, &before);
		let below = opened_by(
			&mut app,
			&[&third],
			serde_json::json!({ "place": { "no_focus": "down" }, "pane": asking }),
		);
		assert_kept(&app, &before);
		let own = opened_by(
			&mut app,
			&[&plain.with_file_name("fourth.txt")],
			serde_json::json!({ "place": { "no_focus": "tab" }, "pane": asking }),
		);
		assert_kept(&app, &before);
		let again = opened_by(
			&mut app,
			&[&other],
			serde_json::json!({ "place": { "no_focus": "default" }, "pane": asking }),
		);
		assert_eq!(again, beside, "the block showing it is the one reported");
		assert_kept(&app, &before);
		assert_eq!((beside.len(), below.len(), own.len()), (1, 1, 1), "every file opened");
		let at = app.session.tab_of(asking).expect("a tab");
		assert!(app.session.tabs[at].holds(beside[0]) && app.session.tabs[at].holds(below[0]));
		assert!(app.session.summoned().contains(&asking), "still summoned");
	}

	/// An open that fails leaves everything as it was and answers with the
	/// error: here the request names a host this window has no session on.
	#[test]
	fn a_failed_no_focus_open_leaves_the_session_as_it_was() {
		const MISSING_HOST: HostId = 200;
		let (mut app, _routed, plain, _dirs) = window();
		let other = plain.with_file_name("other.txt");
		std::fs::write(&other, "other\n").expect("write");
		let tab =
			opened_by(&mut app, &[&plain], serde_json::json!({ "place": { "no_focus": "tab" } }));
		let before = kept(&app);
		let (panes, tabs) = (app.session.panes.len(), app.session.tabs.len());

		let request = request_of(
			&[&other],
			serde_json::json!({ "place": { "no_focus": "right" }, "pane": tab[0] }),
		);
		let Err(message) = open(&mut app, &request, MISSING_HOST) else {
			panic!("a host without a session cannot open the file");
		};
		assert!(message.contains(&*other.to_string_lossy()), "the error names the file: {message}");
		assert_eq!(kept(&app), before, "the shown tab, the focus and every tab's focused block");
		assert_eq!(
			(app.session.panes.len(), app.session.tabs.len()),
			(panes, tabs),
			"nothing opened"
		);
		assert!(
			app.session
				.blocks_showing(&FileRef::local(&other))
				.is_empty()
		);
	}
}
