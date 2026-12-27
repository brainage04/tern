//! `tern remote windows HOST` and `tern remote attach HOST [WINDOW]`: what
//! a host's windows run, and showing one of them in a Tern window instead
//! of the new session connecting would open there.
//!
//! Both connect as a phone does (showing every window, so the connection
//! takes none of the host's window keys), ask the host's daemon what its
//! windows show ([`Client::attend`](crate::daemon::client::Client::attend))
//! and hang up. A window is named as Tern's Switch host window… names it:
//! `1` for the first window (its key is empty), its key for the others.
//! `attach` picks the window asked for, else the only one running panes,
//! else asks on the terminal; then it saves the host and has Tern open a
//! `tern://attach` link ([`Link`]) for it: the running Tern takes it on
//! Windows and Linux, a window of its own opens on macOS (as `tern` typed
//! in a shell does), and the window shows that window of the host
//! (`Session::attach_host_window`).

use std::{
	io::{self, IsTerminal as _, Write as _},
	process::{Command, ExitCode, Stdio},
	time::Duration,
};

use stencil_i18n::{Arg, tr};

use super::{HostSpec, Options, add_host, connect_with, hosts};
use crate::daemon::{QUICK_WINDOW, wire::Summary};

/// What a link starts with: Tern's scheme and the `attach` host.
const PREFIX: &str = "tern://attach";
/// The link format's version (`v`).
const VERSION: &str = "1";
/// The longest link read.
const MAX_LINK: usize = 4 << 10;
/// How long the host gets to say what its windows show.
const ANSWER: Duration = Duration::from_secs(10);

/// A link to a host's window: `tern://attach?v=1&host=<spec>&window=<key>`
/// (query values form-encoded).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Link {
	/// The host, as its spec reads (`[user@]host[:port]`, an endpoint id).
	pub host:   String,
	/// The host's window key (empty: its first window's).
	pub window: String,
}

impl Link {
	/// Reads a link; `None` for anything but a well-formed `tern://attach`
	/// link of [`VERSION`] naming a host (unknown fields are skipped; no
	/// window is the first window).
	pub fn parse(url: &str) -> Option<Self> {
		let url = url.trim();
		if url.len() > MAX_LINK || !is_link(url) {
			return None;
		}
		let parsed = url::Url::parse(url).ok()?;
		let (mut version, mut host, mut window) = (None, None, String::new());
		for (key, value) in parsed.query_pairs() {
			match &*key {
				"v" => version = Some(value.into_owned()),
				"host" => host = Some(value.trim().to_owned()).filter(|h| !h.is_empty()),
				"window" => window = value.into_owned(),
				_ => {},
			}
		}
		if version.as_deref() != Some(VERSION) {
			return None;
		}
		Some(Self { host: host?, window })
	}

	/// The link as text.
	pub fn to_url(&self) -> String {
		let mut query = url::form_urlencoded::Serializer::new(String::new());
		query
			.append_pair("v", VERSION)
			.append_pair("host", &self.host)
			.append_pair("window", &self.window);
		format!("{PREFIX}?{}", query.finish())
	}
}

/// Whether `url` is meant as an attach link (whatever is wrong with it):
/// `tern://attach` in any case, with or without a query.
pub fn is_link(url: &str) -> bool {
	let url = url.trim();
	url.get(..PREFIX.len())
		.is_some_and(|head| head.eq_ignore_ascii_case(PREFIX))
		&& matches!(url.as_bytes().get(PREFIX.len()), None | Some(b'?' | b'/'))
}

/// One window of a host, as its daemon's summary says it.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Window {
	/// Its key (empty: the first window's).
	key:   String,
	/// A window shows it now (else its daemon keeps its sessions running
	/// with no window open).
	open:  bool,
	/// Its panes' labels, in the summary's order.
	panes: Vec<String>,
}

impl Window {
	/// How the command line names it: `1` for the first window.
	fn number(&self) -> &str {
		if self.key.is_empty() { "1" } else { &self.key }
	}

	/// Its line in a listing: number, panes, whether a window shows it,
	/// and its panes' distinct labels (tab-separated).
	fn line(&self) -> String {
		let mut labels: Vec<&str> = Vec::new();
		for label in self
			.panes
			.iter()
			.map(String::as_str)
			.filter(|l| !l.is_empty())
		{
			if !labels.contains(&label) {
				labels.push(label);
			}
		}
		let state = if self.open {
			tr!("daemon.remote_attach.window_open")
		} else {
			tr!("daemon.remote_attach.no_window_open")
		};
		format!(
			"{}\t{}\t{state}\t{}",
			self.number(),
			tr!("daemon.remote_attach.pane_count", count = self.panes.len()),
			labels.join(", "),
		)
	}
}

/// The windows `summary` lists, as Switch host window… lists them: the open
/// ones and those kept with no window open, the quick terminal's aside,
/// the first window first and numbered keys in order.
fn windows_of(summary: &Summary) -> Vec<Window> {
	let mut keys: Vec<(&str, bool)> = summary
		.attached
		.iter()
		.map(|key| (key.as_str(), true))
		.chain(summary.kept.iter().map(|key| (key.as_str(), false)))
		.filter(|(key, _)| *key != QUICK_WINDOW)
		.collect();
	// Keys count from 2 after the empty one: shorter is lower. The sort is
	// stable, so a key both open and kept stays open.
	keys.sort_by_key(|&(key, _)| (key.len(), key));
	keys.dedup_by_key(|(key, _)| *key);
	keys
		.into_iter()
		.map(|(key, open)| Window {
			key: key.to_owned(),
			open,
			panes: summary
				.panes
				.iter()
				.filter(|p| p.window == key)
				.map(|p| p.label.clone())
				.collect(),
		})
		.collect()
}

/// The window key a command line's `window` names: `1` (or `""`) is the
/// first window's empty key, anything else the key itself.
fn window_key(window: &str) -> String {
	match window.trim() {
		"1" => String::new(),
		other => other.to_owned(),
	}
}

/// The host `host` names: a saved host by the name the user gave it, else
/// the address it reads as.
fn resolve(host: &str) -> Result<HostSpec, String> {
	if let Some(saved) = hosts()
		.into_iter()
		.find(|h| h.name.as_deref() == Some(host))
	{
		return Ok(saved.spec);
	}
	host.parse::<HostSpec>().map_err(|error| error.to_string())
}

/// Connects to `spec` and asks what its windows show.
fn look(spec: &HostSpec) -> Result<Vec<Window>, String> {
	let options = Options { every: true, ..Options::default() };
	let (client, _) = connect_with(spec, &options).map_err(|error| error.to_string())?;
	let name = spec.to_string();
	let summary = match client.attend() {
		Some(feed) => feed
			.recv_timeout(ANSWER)
			.ok_or_else(|| tr!("daemon.remote_attach.no_answer", host = name.as_str())),
		None => Err(tr!("daemon.remote_attach.too_old", host = name.as_str())),
	};
	client.detach();
	summary.map(|summary| windows_of(&summary))
}

/// `tern remote windows HOST`: the host's windows, a line each.
pub(super) fn windows_main(args: &[String]) -> ExitCode {
	let [host] = args else {
		stencil_trace::errln!("{}", tr!("daemon.remote_attach.usage"));
		return ExitCode::from(2);
	};
	match resolve(host).and_then(|spec| look(&spec)) {
		Ok(windows) => {
			for window in &windows {
				stencil_trace::outln!("{}", window.line());
			}
			ExitCode::SUCCESS
		},
		Err(error) => {
			stencil_trace::errln!(
				"{}",
				tr!("daemon.remote_attach.windows", error = Arg::display(&error))
			);
			ExitCode::FAILURE
		},
	}
}

/// `tern remote attach HOST [WINDOW]`: shows the host's window `WINDOW`
/// (else the one running panes, else the one the user picks) in Tern.
pub(super) fn attach_main(args: &[String]) -> ExitCode {
	let (host, asked) = match args {
		[host] => (host, None),
		[host, window] => (host, Some(window_key(window))),
		_ => {
			stencil_trace::errln!("{}", tr!("daemon.remote_attach.usage"));
			return ExitCode::from(2);
		},
	};
	match attach(host, asked) {
		Ok(()) => ExitCode::SUCCESS,
		Err(error) => {
			stencil_trace::errln!(
				"{}",
				tr!("daemon.remote_attach.attach", error = Arg::display(&error))
			);
			ExitCode::FAILURE
		},
	}
}

/// [`attach_main`]: picks the window, saves the host and opens the link.
fn attach(host: &str, asked: Option<String>) -> Result<(), String> {
	let spec = resolve(host)?;
	let windows = look(&spec)?;
	let window = match asked {
		Some(key) => windows
			.iter()
			.find(|w| w.key == key)
			.ok_or_else(|| no_such_window(host, &key, &windows))?,
		None => pick(host, &windows)?,
	};
	add_host(&spec).map_err(|error| error.to_string())?;
	let link = Link { host: spec.to_string(), window: window.key.clone() };
	launch(&link.to_url()).map_err(|error| {
		tr!("daemon.remote_attach.cannot_start_tern", error = Arg::display(&error))
	})?;
	stencil_trace::outln!(
		"{}",
		tr!("daemon.remote_attach.showing", window = window.number(), host = host)
	);
	Ok(())
}

/// Why `window` names none of `host`'s `windows`, naming those it has.
fn no_such_window(host: &str, window: &str, windows: &[Window]) -> String {
	let named: Vec<&str> = windows.iter().map(Window::number).collect();
	tr!(
		"daemon.remote_attach.no_such_window",
		host = host,
		window = if window.is_empty() { "1" } else { window },
		windows = named.join(", ").as_str(),
	)
}

/// The window to attach to when none was named: the only one running
/// panes; with several, the one the user types at the terminal after
/// their list (none to type at: the list, and why).
fn pick<'a>(host: &str, windows: &'a [Window]) -> Result<&'a Window, String> {
	let running: Vec<&Window> = windows.iter().filter(|w| !w.panes.is_empty()).collect();
	match running.as_slice() {
		[] => Err(tr!("daemon.remote_attach.nothing_running", host = host)),
		[only] => Ok(only),
		several => {
			for window in several {
				stencil_trace::errln!("{}", window.line());
			}
			if !(io::stdin().is_terminal() && io::stderr().is_terminal()) {
				return Err(tr!("daemon.remote_attach.name_one", host = host));
			}
			let numbers: Vec<&str> = several.iter().map(|w| w.number()).collect();
			let question = tr!("daemon.remote_attach.which", windows = numbers.join(", ").as_str());
			// A closed terminal reads as no answer.
			let mut answer = String::new();
			if write!(io::stderr().lock(), "{question} ").is_err()
				|| io::stdin().read_line(&mut answer).is_err()
			{
				return Err(tr!("daemon.remote_attach.name_one", host = host));
			}
			let key = window_key(&answer);
			several
				.iter()
				.copied()
				.find(|w| w.key == key)
				.ok_or_else(|| no_such_window(host, &key, windows))
		},
	}
}

/// Has Tern open `url`: this executable launched with it to open, detached
/// from this process (on macOS responsible for itself,
/// `stencil_os::responsibility`, as Tern opened from the Dock is).
fn launch(url: &str) -> io::Result<()> {
	let mut command = Command::new(crate::daemon::launch_program(std::env::current_exe()?));
	command
		.arg(stencil_platform::OPEN_URL_FLAG)
		.arg(url)
		.stdin(Stdio::null())
		.stdout(Stdio::null())
		.stderr(Stdio::null());
	#[cfg(unix)]
	{
		use std::os::unix::process::CommandExt as _;
		command.process_group(0);
		// SAFETY: `restore` is async-signal-safe. The window's shells get
		// the user's open-file limit, not one this process raised to.
		unsafe { command.pre_exec(stencil_os::open_files::restore) };
	}
	#[cfg(target_os = "macos")]
	stencil_os::responsibility::disclaim(&mut command)?;
	command.spawn().map(|child| {
		tracing::debug!(pid = child.id(), "window process spawned for an attach link");
	})
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::{
		attention::AttentionState,
		daemon::wire::{PaneSummary, Summary},
	};

	fn pane(pane: u64, window: &str, label: &str) -> PaneSummary {
		PaneSummary {
			pane,
			window: window.to_owned(),
			label: label.to_owned(),
			program: String::from("zsh"),
			cwd: String::from("~"),
			state: AttentionState::Idle,
			message: String::new(),
			state_ms: 0,
			approval: None,
			shown: false,
		}
	}

	#[test]
	fn a_link_names_the_host_and_its_window_and_reads_back() {
		let first = Link { host: String::from("me@box:7900"), window: String::new() };
		assert_eq!(Link::parse(&first.to_url()), Some(first));
		let other = Link { host: String::from("box"), window: String::from("a b&c") };
		assert_eq!(Link::parse(&other.to_url()), Some(other));
		assert_eq!(
			Link::parse("TERN://attach?v=1&host=box"),
			Some(Link { host: String::from("box"), window: String::new() })
		);
		assert_eq!(Link::parse("tern://attach?v=2&host=box&window=2"), None);
		assert_eq!(Link::parse("tern://attach?v=1&host=%20&window=2"), None);
		assert!(!is_link("tern://attachment?v=1&host=box"));
		assert!(!is_link("tern://omp?v=1&pane=7"));
	}

	#[test]
	fn windows_list_open_then_kept_with_their_panes_and_never_the_quick_terminal() {
		let summary = Summary {
			panes: vec![
				pane(1, "", "zsh"),
				pane(2, "2", "nvim"),
				pane(3, "2", "nvim"),
				pane(4, "10", "cargo"),
				pane(5, QUICK_WINDOW, "zsh"),
			],
			attached: vec![String::from("2"), String::new(), String::from(QUICK_WINDOW)],
			kept: vec![String::from("10"), String::from("2")],
			..Summary::default()
		};
		let windows = windows_of(&summary);
		let listed: Vec<(&str, bool, usize)> = windows
			.iter()
			.map(|w| (w.number(), w.open, w.panes.len()))
			.collect();
		assert_eq!(listed, [("1", true, 1), ("2", true, 2), ("10", false, 1)]);
		assert_eq!(windows[1].line().split('\t').nth(3), Some("nvim"), "labels once each");
	}

	#[test]
	fn the_first_window_is_one_on_the_command_line() {
		assert_eq!(window_key("1"), "");
		assert_eq!(window_key(""), "");
		assert_eq!(window_key(" 3\n"), "3");
	}

	#[test]
	fn with_one_window_running_panes_attach_needs_no_question() {
		let windows = [Window { key: String::new(), open: true, panes: Vec::new() }, Window {
			key:   String::from("3"),
			open:  false,
			panes: vec![String::from("omp")],
		}];
		assert_eq!(pick("box", &windows).map(|w| w.key.as_str()), Ok("3"));
		let idle = [Window { key: String::new(), open: true, panes: Vec::new() }];
		assert!(pick("box", &idle).is_err(), "nothing running to attach to");
	}
}
