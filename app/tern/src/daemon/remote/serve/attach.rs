//! The session daemon an authenticated client is relayed to: the user's
//! own (user mode), found or started, or the one a real login starts for
//! the account it acts as (system mode).

use std::{
	io,
	path::Path,
	time::{Duration, Instant},
};
#[cfg(unix)]
use std::{
	path::PathBuf,
	process::{Child, Stdio},
};

#[cfg(unix)]
use stencil_net::gate::PeerAddr;
#[cfg(unix)]
use tokio::net::UnixStream;

#[cfg(unix)]
use super::{Server, connection::Authed};
#[cfg(unix)]
use crate::daemon::remote::{access::Pam, login};
use crate::daemon::{identity, transport::AsyncClientStream};

/// How long a freshly started daemon (user mode) gets to answer.
const STARTUP: Duration = Duration::from_secs(5);

/// The session daemon an authenticated client is relayed to.
pub(super) struct Attached {
	/// The connection to it.
	pub(super) daemon: AsyncClientStream,
	/// The login helper that started it (system mode), which stays until
	/// the connection ends.
	#[cfg(unix)]
	pub(super) login:  Option<Child>,
}

impl Attached {
	/// This user's own daemon, `daemon` (user mode).
	pub(super) const fn own(daemon: AsyncClientStream) -> Self {
		Self {
			daemon,
			#[cfg(unix)]
			login: None,
		}
	}
}

/// This user's session daemon (user mode): found, or started, unless its
/// user stopped it at the machine (`daemon::held_refusal`): the client
/// then hears that its sessions were stopped there.
#[tracing::instrument(level = "debug", skip_all, name = "remote_attach")]
pub(super) async fn own_daemon() -> io::Result<AsyncClientStream> {
	let socket = crate::daemon::socket_path().ok_or_else(|| {
		io::Error::other(
			stencil_i18n::tr!("daemon.remote_serve_attach.no_directory_s_socket",).into_owned(),
		)
	})?;
	match connect_daemon(&socket).await {
		Ok(daemon) => return Ok(daemon),
		// Another user's (or an elevated) daemon holds the pipe: one
		// started here could not take it.
		Err(error) if cfg!(windows) && error.kind() == io::ErrorKind::PermissionDenied => {
			return Err(error);
		},
		Err(_) => {},
	}
	if let Some(why) = crate::daemon::held_refusal(&socket, &identity::hostname()) {
		return Err(io::Error::other(why));
	}
	// What the daemon would refuse to start in, said here rather than as
	// its socket missing.
	#[cfg(unix)]
	if let Some(dir) = socket.parent().filter(|d| !d.is_empty()) {
		crate::daemon::transport::prepare_dir(dir)?;
	}
	// The remote service has no window. On macOS its new session daemon must
	// outlive desktop logout too, not register or kickstart the app's graphical
	// launch agent.
	crate::daemon::client::spawn_daemon(&std::env::current_exe()?, &socket)?;
	let deadline = Instant::now() + STARTUP;
	loop {
		match connect_daemon(&socket).await {
			Ok(daemon) => return Ok(daemon),
			Err(error) if Instant::now() >= deadline => {
				let log =
					stencil_trace::log_dir().map_or_default(|dir| format!(" in {}", dir.display()));
				return Err(io::Error::new(
					error.kind(),
					format!(
						"the session daemon did not start ({}: {error}); its log{log} says why",
						socket.display()
					),
				));
			},
			Err(_) => tokio::time::sleep(Duration::from_millis(20)).await,
		}
	}
}

/// Connects to this user's session daemon on `socket`.
///
/// # Errors
/// When nothing listens there; on Windows also when the pipe's server is
/// not this user's process.
async fn connect_daemon(socket: &Path) -> io::Result<AsyncClientStream> {
	#[cfg(unix)]
	{
		UnixStream::connect(socket).await
	}
	// The pipe's owner is checked as it opens, which may wait for a busy
	// pipe: off the event loop.
	#[cfg(windows)]
	{
		use crate::daemon::transport;
		let socket = socket.to_path_buf();
		stencil_os::unblock(stencil_thread::Qos::User, move || {
			transport::connect(&socket).and_then(transport::into_async)
		})
		.await?
	}
}

/// The session daemon of the account `authed` acts as, through a real
/// login (system mode; the helper stays until the connection ends).
#[cfg(unix)]
#[tracing::instrument(level = "debug", skip_all, name = "remote_attach")]
pub(super) async fn login_session(
	server: &Server,
	authed: &Authed,
	peer: &PeerAddr,
) -> io::Result<Attached> {
	let (user, uid) = (authed.account.name.clone(), authed.account.uid);
	let identity = authed.identity.to_env();
	let from = peer.origin();
	let pam = server.pam().map_err(io::Error::other)?;
	stencil_os::unblock(stencil_thread::Qos::User, move || {
		let (socket, child) = login_helper(&user, &from, &identity, pam)?;
		let stream = login::connect_owned(&socket, uid)?;
		stream.set_nonblocking(true)?;
		Ok((stream, child))
	})
	.await?
	.and_then(|(stream, child)| {
		Ok(Attached { daemon: UnixStream::from_std(stream)?, login: Some(child) })
	})
}

/// Starts `tern remote login` for `user` and waits for its `ready SOCKET`.
#[cfg(unix)]
#[tracing::instrument(level = "debug", skip_all, name = "remote_login_helper")]
fn login_helper(user: &str, from: &str, identity: &str, pam: Pam) -> io::Result<(PathBuf, Child)> {
	use std::{io::BufRead as _, os::unix::process::CommandExt as _};
	let pam = match pam {
		Pam::Required => "required",
		Pam::Optional => "optional",
	};
	let mut command = std::process::Command::new(std::env::current_exe()?);
	crate::daemon::preserve_launch_link(&mut command);
	command
		.args([
			"remote",
			"login",
			"--user",
			user,
			"--from",
			from,
			"--identity",
			identity,
			"--pam",
			pam,
		])
		.stdin(Stdio::piped())
		.stdout(Stdio::piped())
		.stderr(Stdio::inherit());
	// SAFETY: `restore` is async-signal-safe. The helper finds (and gives
	// the user's daemon) the service's open-file limit, not the one this
	// process raised to.
	unsafe { command.pre_exec(stencil_os::open_files::restore) };
	let mut child = command.spawn()?;
	tracing::debug!(program = "tern", pid = child.id(), "login helper spawned");
	let mut line = String::new();
	if let Some(stdout) = child.stdout.take() {
		std::io::BufReader::new(stdout).read_line(&mut line)?;
	}
	match line.trim_end().split_once(' ') {
		Some(("ready", socket)) => Ok((PathBuf::from(socket), child)),
		other => {
			drop(child.stdin.take());
			let _ = child.wait();
			let why = other.map_or("the login helper said nothing", |(_, why)| why);
			Err(io::Error::other(format!("login: {why}")))
		},
	}
}
