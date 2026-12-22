//! `tern docs`: Tern's book, built in ([`tern_docs`]), on the command
//! line.
//!
//! `tern docs` lists the pages, `tern docs PAGE` prints one, and
//! `tern docs search WORD…` finds the sections holding every word; `--json`
//! prints each as JSON. omp reads the book this way from Tern's panes.
//! `--pane` opens the contents, the page or the best hit's page in a file
//! block of the running Tern instead ([`crate::manual`]), as `tern open`
//! opens files.
//!
//! On a terminal ([`style::color`]) it speaks the command line's palette:
//! parts and headings bold magenta, paths and code cyan with their fences
//! and backticks dim, a hit's line number and dashes dim, its heading bold
//! and the query's words in bold yellow, links underlined. Styles never move
//! a character: without them the text is the same.

use std::process::ExitCode;

use serde::Serialize;
use stencil_harness::style::{self, ACCENT, DIM, LINK, LITERAL, MARK, PLACEHOLDER};
use stencil_i18n::{Arg, tr};
use tern_docs::{Hit, Page};

use crate::daemon::open::{self, Place, Target};

/// How many hits `tern docs search` prints unless `--limit` says.
const LIMIT: usize = 20;

/// How many hits an unknown page suggests.
const SUGGESTIONS: usize = 5;

/// What the command line asks for.
#[derive(Debug, PartialEq, Eq)]
struct Args {
	/// The words after `docs`, flags aside.
	words: Vec<String>,
	/// `--json`.
	json:  bool,
	/// `--limit N`.
	limit: usize,
	/// `--help` or `-h`.
	help:  bool,
	/// `--pane`.
	pane:  bool,
}

/// Runs `tern docs …` (the process's arguments).
pub fn main() -> ExitCode {
	let args = match parse(std::env::args().skip(2)) {
		Ok(args) => args,
		Err(why) => return usage_error(&why),
	};
	let color = style::color();
	if args.help {
		let help = tr!("cli.docs.help", usage = Arg::display(&tr!("cli.docs.usage")));
		let mut out = String::new();
		markdown(&mut out, color, &help);
		stencil_trace::outln!("{}", out.trim_end());
		return ExitCode::SUCCESS;
	}
	if args.pane {
		if args.json {
			return usage_error(&tr!("cli.docs.pane_or_json"));
		}
		return pane(&args.words);
	}
	match args.words.split_first() {
		None => list(args.json, color),
		Some((verb, query)) if verb == "search" => {
			if query.is_empty() {
				return usage_error(&tr!("cli.docs.search_needs_words"));
			}
			search(&query.join(" "), args.limit, args.json, color)
		},
		Some(_) => show(&args.words.join(" "), args.json, color),
	}
}

/// The arguments after `docs`.
fn parse(args: impl IntoIterator<Item = String>) -> Result<Args, String> {
	let mut parsed =
		Args { words: Vec::new(), json: false, limit: LIMIT, help: false, pane: false };
	let mut args = args.into_iter();
	while let Some(arg) = args.next() {
		match arg.as_str() {
			"--json" => parsed.json = true,
			"--help" | "-h" => parsed.help = true,
			"--pane" => parsed.pane = true,
			"--limit" => {
				let value = args
					.next()
					.ok_or_else(|| tr!("cli.docs.needs_a_value", flag = Arg::display(&arg)))?;
				parsed.limit = limit(&value)?;
			},
			_ if arg.starts_with("--limit=") => parsed.limit = limit(&arg["--limit=".len()..])?,
			_ if arg.starts_with('-') && arg.len() > 1 => {
				return Err(tr!("cli.docs.unknown_flag", flag = Arg::display(&arg)));
			},
			_ => parsed.words.push(arg),
		}
	}
	Ok(parsed)
}

/// `--limit`'s `value`: a count of at least 1.
fn limit(value: &str) -> Result<usize, String> {
	value
		.parse()
		.ok()
		.filter(|n| *n > 0)
		.ok_or_else(|| tr!("cli.docs.not_a_count", value = Arg::display(&value)))
}

/// Says why the command line is wrong, then the usage; exit code 2.
fn usage_error(why: &str) -> ExitCode {
	stencil_trace::errln!(
		"{}",
		tr!(
			"cli.docs.usage_error",
			why = Arg::display(&why),
			usage = Arg::display(&tr!("cli.docs.usage")),
		)
	);
	ExitCode::from(2)
}

/// A page as `--json` lists it.
#[derive(Serialize)]
struct Listed {
	/// Its path (`guide/remote`).
	path:  &'static str,
	/// Its title.
	title: &'static str,
	/// Its part of the book.
	part:  &'static str,
}

impl From<&'static Page> for Listed {
	fn from(page: &'static Page) -> Self {
		Self { path: page.path, title: page.title, part: page.part }
	}
}

/// A hit as `--json` prints it.
#[derive(Serialize)]
struct Found<'a> {
	/// Its page's path.
	path:    &'static str,
	/// Its page's title.
	title:   &'static str,
	/// Its line in the page, from 1.
	line:    usize,
	/// Its section's heading.
	heading: Option<&'static str>,
	/// The line, cut.
	excerpt: &'a str,
}

impl<'a> From<&'a Hit> for Found<'a> {
	fn from(hit: &'a Hit) -> Self {
		Self {
			path:    hit.page.path,
			title:   hit.page.title,
			line:    hit.line,
			heading: hit.heading,
			excerpt: &hit.excerpt,
		}
	}
}

/// Prints `value` as JSON.
fn print_json(value: &impl Serialize) {
	match serde_json::to_string_pretty(value) {
		Ok(json) => stencil_trace::outln!("{json}"),
		Err(error) => tracing::error!("tern docs: {error}"),
	}
}

/// `tern docs`: every page's path and title, under its part.
fn list(json: bool, color: bool) -> ExitCode {
	let pages = tern_docs::pages();
	if json {
		print_json(&pages.iter().map(Listed::from).collect::<Vec<_>>());
		return ExitCode::SUCCESS;
	}
	let width = pages.iter().map(|page| page.path.len()).max().unwrap_or(0);
	let mut out = String::new();
	let mut part = None;
	for page in pages {
		if part != Some(page.part) {
			if part.is_some() {
				out.push('\n');
			}
			if !page.part.is_empty() {
				style::put(&mut out, color, ACCENT, page.part);
				out.push('\n');
			}
			part = Some(page.part);
		}
		listed(&mut out, color, page, width);
		out.push('\n');
	}
	stencil_trace::outln!("{}", out.trim_end());
	ExitCode::SUCCESS
}

/// Appends `page` as a list shows it: indented, its path padded to `width`,
/// then its title.
fn listed(out: &mut String, color: bool, page: &Page, width: usize) {
	out.push_str("  ");
	style::put(out, color, PLACEHOLDER, page.path);
	out.extend(std::iter::repeat_n(' ', width.saturating_sub(page.path.len()) + 2));
	out.push_str(page.title);
}

/// `tern docs PAGE`: the page's Markdown; an unknown page suggests the
/// nearest and exits 2.
fn show(name: &str, json: bool, color: bool) -> ExitCode {
	if let Some(page) = tern_docs::page(name) {
		if json {
			/// A page as `--json` prints it.
			#[derive(Serialize)]
			struct Shown {
				/// Its path, title and part.
				#[serde(flatten)]
				page: Listed,
				/// Its Markdown.
				text: &'static str,
			}
			print_json(&Shown { page: Listed::from(page), text: page.text });
		} else {
			let mut out = String::with_capacity(page.text.len());
			markdown(&mut out, color, page.text.trim_end());
			stencil_trace::outln!("{}", out.trim_end());
		}
		return ExitCode::SUCCESS;
	}
	no_page(name)
}

/// Says there is no page `name`, with the nearest pages; exit code 2.
fn no_page(name: &str) -> ExitCode {
	stencil_trace::errln!("{}", tr!("cli.docs.no_page", name = Arg::display(&name)));
	let suggestions = suggest(name);
	if !suggestions.is_empty() {
		stencil_trace::errln!("{}", tr!("cli.docs.did_you_mean"));
		for line in &suggestions {
			stencil_trace::errln!("  {line}");
		}
	}
	stencil_trace::errln!("{}", tr!("cli.docs.list_hint"));
	ExitCode::from(2)
}

/// `tern docs --pane [PAGE | search WORD…]`: the contents, the page, or the
/// best hit's page at its line, in a file block of the running Tern (else
/// one it starts), beside the pane it runs in.
fn pane(words: &[String]) -> ExitCode {
	let (page, line) = match words.split_first() {
		None => (None, None),
		Some((verb, query)) if verb == "search" => {
			if query.is_empty() {
				return usage_error(&tr!("cli.docs.search_needs_words"));
			}
			let query = query.join(" ");
			let Some(hit) = tern_docs::search(&query, 1).into_iter().next() else {
				stencil_trace::errln!(
					"{}",
					tr!("cli.docs.nothing_matches", query = Arg::display(&query))
				);
				return ExitCode::SUCCESS;
			};
			(Some(hit.page), u32::try_from(hit.line).ok())
		},
		Some(_) => {
			let name = words.join(" ");
			match tern_docs::page(&name) {
				Some(page) => (Some(page), None),
				None => return no_page(&name),
			}
		},
	};
	let opened = crate::manual::root().and_then(|root| {
		let path = page
			.map_or_else(|| crate::manual::contents(&root), |page| crate::manual::file(&root, page));
		let target = Target { path: path.to_string_lossy().into_owned(), line, col: None };
		open::open(&[target], Place::Default, false, false, None)
	});
	match opened {
		Ok(_) => ExitCode::SUCCESS,
		Err(error) => {
			stencil_trace::errln!(
				"{}",
				tr!("cli.docs.pane_failed", error = Arg::display(&error.to_string()))
			);
			ExitCode::FAILURE
		},
	}
}

/// The pages nearest `name`, a line each: those whose path or title holds
/// every word of it (`guide/remot` is `guide remot`), else the search's hits
/// for them (a page each), else the pages whose path or title holds the most
/// of them.
fn suggest(name: &str) -> Vec<String> {
	let name = name.strip_suffix(".md").unwrap_or(name);
	let words: Vec<String> = name
		.split(|c: char| !c.is_alphanumeric())
		.filter(|word| word.len() > 1)
		.map(str::to_lowercase)
		.collect();
	let pages = tern_docs::pages();
	let named = |page: &Page| {
		let (path, title) = (page.path.to_lowercase(), page.title.to_lowercase());
		words
			.iter()
			.filter(|word| path.contains(word.as_str()) || title.contains(word.as_str()))
			.count()
	};
	let listed = |page: &Page| format!("{}  {}", page.path, page.title);
	let mut by_name: Vec<(usize, &Page)> = pages
		.iter()
		.map(|page| (named(page), page))
		.filter(|(n, _)| *n > 0)
		.collect();
	if by_name.iter().any(|(n, _)| *n == words.len()) {
		by_name.retain(|(n, _)| *n == words.len());
		return by_name
			.into_iter()
			.take(SUGGESTIONS)
			.map(|(_, page)| listed(page))
			.collect();
	}
	let mut hits = tern_docs::search(&words.join(" "), SUGGESTIONS * 4);
	let mut seen: Vec<&str> = Vec::new();
	hits.retain(|hit| {
		let new = !seen.contains(&hit.page.path);
		seen.push(hit.page.path);
		new
	});
	if !hits.is_empty() {
		return hits.iter().take(SUGGESTIONS).map(Hit::to_string).collect();
	}
	// Stable: equally near pages keep the book's order.
	by_name.sort_by_key(|(n, _)| std::cmp::Reverse(*n));
	by_name
		.into_iter()
		.take(SUGGESTIONS)
		.map(|(_, page)| listed(page))
		.collect()
}

/// `tern docs search QUERY`: at most `limit` hits, a line each.
fn search(query: &str, limit: usize, json: bool, color: bool) -> ExitCode {
	let hits = tern_docs::search(query, limit);
	if json {
		print_json(&hits.iter().map(Found::from).collect::<Vec<_>>());
	} else if hits.is_empty() {
		stencil_trace::errln!("{}", tr!("cli.docs.nothing_matches", query = Arg::display(&query)));
	} else if color {
		let words = words(query);
		let mut out = String::new();
		for hit in &hits {
			found(&mut out, hit, &words);
			out.push('\n');
		}
		stencil_trace::outln!("{}", out.trim_end());
	} else {
		for hit in &hits {
			stencil_trace::outln!("{hit}");
		}
	}
	ExitCode::SUCCESS
}

/// `query`'s words as the search takes them: runs of letters and digits,
/// lowercased.
fn words(query: &str) -> Vec<String> {
	query
		.split(|c: char| !c.is_alphanumeric())
		.filter(|word| !word.is_empty())
		.map(str::to_lowercase)
		.collect()
}

/// Appends `hit` styled, laid out as its plain line ([`Hit`]'s `Display`):
/// the path, `:line` dim, the heading bold, the dash dim, then the excerpt,
/// the words of the query marked in both.
fn found(out: &mut String, hit: &Hit, words: &[String]) {
	style::put(out, true, PLACEHOLDER, hit.page.path);
	style::put(out, true, DIM, &format!(":{}", hit.line));
	out.push_str("  ");
	marked(out, LITERAL, hit.heading.unwrap_or(hit.page.title), words);
	style::put(out, true, DIM, " — ");
	marked(out, "", &hit.excerpt, words);
}

/// Appends `text` in `sgr`, each word of it that starts with one of `words`
/// (ignoring case) marked there, as the search matches them.
fn marked(out: &mut String, sgr: &str, text: &str, words: &[String]) {
	let mut plain = 0;
	let mut at = 0;
	while let Some((start, c)) = text[at..].char_indices().next().map(|(i, c)| (at + i, c)) {
		let starts_word = c.is_alphanumeric()
			&& text[..start]
				.chars()
				.next_back()
				.is_none_or(|before| !before.is_alphanumeric());
		let hit = starts_word
			.then(|| {
				words
					.iter()
					.filter(|word| {
						text[start..]
							.get(..word.len())
							.is_some_and(|head| head.eq_ignore_ascii_case(word))
					})
					.map(String::len)
					.max()
			})
			.flatten();
		match hit {
			Some(len) => {
				style::put(out, true, sgr, &text[plain..start]);
				style::put(out, true, MARK, &text[start..start + len]);
				at = start + len;
				plain = at;
			},
			None => at = start + c.len_utf8(),
		}
	}
	style::put(out, true, sgr, &text[plain..]);
}

/// Appends Markdown `text` styled when `color`, line for line: headings
/// bold magenta, fenced code cyan between dim fences, `code` spans cyan
/// between dim backticks, `**strong**` bold, links underlined with their
/// targets dim, list and quote marks and table pipes dim.
fn markdown(out: &mut String, color: bool, text: &str) {
	if !color {
		out.push_str(text);
		return;
	}
	// The open fence: its character and how many of it.
	let mut fence: Option<(u8, usize)> = None;
	for line in text.split_inclusive('\n') {
		let (body, end) = line
			.strip_suffix('\n')
			.map_or((line, ""), |body| (body, "\n"));
		let trimmed = body.trim_start();
		let run = |c: u8| trimmed.bytes().take_while(|&b| b == c).count();
		match fence {
			Some((c, n)) => {
				let closes = run(c) >= n && trimmed.trim_start_matches(char::from(c)).trim().is_empty();
				if closes {
					fence = None;
				}
				style::put(out, true, if closes { DIM } else { PLACEHOLDER }, body);
			},
			None if run(b'`') >= 3 || run(b'~') >= 3 => {
				let c = trimmed.as_bytes()[0];
				fence = Some((c, run(c)));
				style::put(out, true, DIM, body);
			},
			None if heading(trimmed) => style::put(out, true, ACCENT, body),
			None if trimmed.starts_with("<!--") => style::put(out, true, DIM, body),
			None => block(out, body),
		}
		out.push_str(end);
	}
}

/// Whether `line` (its indent trimmed) is an ATX heading: one to six `#`
/// and a space, or nothing more.
fn heading(line: &str) -> bool {
	let hashes = line.bytes().take_while(|&b| b == b'#').count();
	(1..=6).contains(&hashes)
		&& line[hashes..]
			.chars()
			.next()
			.is_none_or(char::is_whitespace)
}

/// Appends a prose line: its leading list or quote mark dim, then its
/// spans ([`spans`]); a table row's pipes dim.
fn block(out: &mut String, line: &str) {
	let indent = line.len() - line.trim_start().len();
	let rest = &line[indent..];
	let ordered = rest.bytes().take_while(u8::is_ascii_digit).count();
	let mark = if rest.starts_with("- ")
		|| rest.starts_with("* ")
		|| rest.starts_with("+ ")
		|| rest.starts_with("> ")
	{
		2
	} else if ordered > 0 && rest[ordered..].starts_with(". ") {
		ordered + 2
	} else {
		0
	};
	out.push_str(&line[..indent]);
	style::put(out, true, DIM, &rest[..mark]);
	let rest = &rest[mark..];
	if rest.starts_with('|') {
		for (i, cell) in rest.split('|').enumerate() {
			if i > 0 {
				style::put(out, true, DIM, "|");
			}
			spans(out, cell);
		}
	} else {
		spans(out, rest);
	}
}

/// Appends `text`'s inline Markdown: `code` spans (any run of backticks,
/// closed by the same run) cyan between dim backticks; between them,
/// [`strong`] text. An unclosed run of backticks is text.
fn spans(out: &mut String, mut text: &str) {
	while let Some(start) = text.find('`') {
		strong(out, &text[..start]);
		let run = text[start..].bytes().take_while(|&b| b == b'`').count();
		let ticks = &text[start..start + run];
		let after = &text[start + run..];
		let close = after.match_indices(ticks).find(|&(at, _)| {
			after.as_bytes().get(at + run) != Some(&b'`')
				&& (at == 0 || after.as_bytes()[at - 1] != b'`')
		});
		if let Some((end, _)) = close {
			style::put(out, true, DIM, ticks);
			style::put(out, true, PLACEHOLDER, &after[..end]);
			style::put(out, true, DIM, ticks);
			text = &after[end + run..];
		} else {
			strong(out, ticks);
			text = after;
		}
	}
	strong(out, text);
}

/// Appends `text` with `**strong**` pairs bold (their stars dim) and its
/// links (`[text](target)`) underlined, their brackets and targets dim; a
/// lone `**` is text.
fn strong(out: &mut String, mut text: &str) {
	while let Some(start) = text.find("**") {
		let Some(len) = text[start + 2..].find("**") else {
			break;
		};
		links(out, &text[..start]);
		style::put(out, true, DIM, "**");
		style::put(out, true, LITERAL, &text[start + 2..start + 2 + len]);
		style::put(out, true, DIM, "**");
		text = &text[start + 2 + len + 2..];
	}
	links(out, text);
}

/// Appends `text` with its links (`[text](target)`) underlined, their
/// brackets and targets dim.
fn links(out: &mut String, mut text: &str) {
	while let Some(open) = text.find('[') {
		let Some(close) = text[open..].find("](").map(|at| open + at) else {
			break;
		};
		let Some(end) = text[close..].find(')').map(|at| close + at) else {
			break;
		};
		out.push_str(&text[..open]);
		style::put(out, true, DIM, "[");
		style::put(out, true, LINK, &text[open + 1..close]);
		style::put(out, true, DIM, &text[close..=end]);
		text = &text[end + 1..];
	}
	out.push_str(text);
}

#[cfg(test)]
mod tests {
	use super::*;

	fn parsed(line: &str) -> Result<Args, String> {
		parse(line.split_whitespace().map(str::to_owned))
	}

	#[test]
	fn flags_go_anywhere_and_unknown_ones_are_errors() {
		let args = parsed("search --json remote --limit 3 update").expect("parses");
		assert_eq!(args, Args {
			words: vec!["search".into(), "remote".into(), "update".into()],
			json:  true,
			limit: 3,
			help:  false,
			pane:  false,
		});
		assert_eq!(parsed("search x --limit=7").map(|args| args.limit), Ok(7));
		assert!(parsed("search x --limit 0").is_err());
		assert!(parsed("search x --limit").is_err());
		assert!(parsed("--frobnicate").is_err());
	}

	#[test]
	fn an_unknown_page_suggests_the_nearest() {
		let suggestions = suggest("guide/remot");
		assert!(
			suggestions
				.first()
				.is_some_and(|line| line.starts_with("guide/remote ")),
			"{suggestions:?}"
		);
		assert!(!suggest("unattended boot").is_empty());
	}

	/// `text` without its SGR sequences.
	fn plain(text: &str) -> String {
		let mut out = String::new();
		let mut rest = text;
		while let Some(at) = rest.find("\x1b[") {
			out.push_str(&rest[..at]);
			rest = rest[at..].split_once('m').map_or("", |(_, after)| after);
		}
		out.push_str(rest);
		out
	}

	#[test]
	fn styles_mark_markdown_without_moving_a_character() {
		let text = "# Remote hosts\n\n- Run `tern remote update HOST`, then ``a ` b``.\n1. **Bold** \
		            and [the guide](guide/remote.md); a lone ` and ** stay.\n| a | `b` \
		            |\n\n````sh\n```\n# not a heading\n````\n<!-- note -->\n";
		let mut out = String::new();
		markdown(&mut out, true, text);
		assert_eq!(plain(&out), text);
		for styled in [
			"\x1b[1;35m# Remote hosts\x1b[0m",
			"\x1b[2m- \x1b[0mRun \x1b[2m`\x1b[0m\x1b[36mtern remote update HOST\x1b[0m\x1b[2m`\x1b[0m",
			"\x1b[2m``\x1b[0m\x1b[36ma ` b\x1b[0m\x1b[2m``\x1b[0m",
			"\x1b[2m**\x1b[0m\x1b[1mBold\x1b[0m\x1b[2m**\x1b[0m",
			"\x1b[2m[\x1b[0m\x1b[4mthe guide\x1b[0m\x1b[2m](guide/remote.md)\x1b[0m",
			"\x1b[36m```\x1b[0m\n\x1b[36m# not a heading\x1b[0m\n\x1b[2m````\x1b[0m",
			"\x1b[2m<!-- note -->\x1b[0m",
		] {
			assert!(out.contains(styled), "{styled:?} in {out:?}");
		}
		let mut bare = String::new();
		markdown(&mut bare, false, text);
		assert_eq!(bare, text);
	}

	#[test]
	fn a_styled_hit_reads_as_its_plain_line_with_the_query_marked() {
		let hits = tern_docs::search("remote update", 5);
		let hit = hits.first().expect("a hit");
		let mut out = String::new();
		found(&mut out, hit, &words("Remote-update"));
		assert_eq!(plain(&out), hit.to_string());
		assert!(out.contains("\x1b[1;33m"), "{out:?}");
		let mut marks = String::new();
		marked(&mut marks, "", "Updates outdated remotes", &words("update remote"));
		assert_eq!(marks, "\x1b[1;33mUpdate\x1b[0ms outdated \x1b[1;33mremote\x1b[0ms");
	}
}
