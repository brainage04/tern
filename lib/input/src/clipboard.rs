//! The clipboard a paste reads: its contents ([`ClipboardData`]) and the
//! on-demand reader a host or headless session hands a document
//! ([`Clipboard`]).

use std::path::PathBuf;

use crate::Image;

/// The clipboard type of Markdown source.
///
/// It is named as this host names raw flavors ([`ClipboardData::custom`]):
/// the UTI Apple hosts declare for Markdown,
/// elsewhere its MIME type. A rendered Markdown editor's copy puts its
/// Markdown here beside the plain text, and its paste reads it back.
pub const MARKDOWN_FLAVOR: &str = if cfg!(target_vendor = "apple") {
	"net.daringfireball.markdown"
} else {
	stencil_filetype::mime::TEXT_MARKDOWN
};

/// The native clipboard type for an SVG image beside its bitmap fallback.
pub const SVG_FLAVOR: &str = if cfg!(target_vendor = "apple") {
	"public.svg-image"
} else {
	stencil_filetype::mime::IMAGE_SVG_XML
};

/// Clipboard contents in several flavors (Electron's `clipboard` read/write
/// of text, HTML, images and files, plus raw flavors of any type).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ClipboardData {
	/// Plain text.
	pub text:      Option<String>,
	/// HTML markup (a fragment).
	pub html:      Option<String>,
	/// A bitmap.
	pub image:     Option<Image>,
	/// An image the browser draws from SVG as the PNG it writes, inside the
	/// copy's user gesture (where a write after the picture is rendered could
	/// be refused). Only the web host reads it; native exports render the
	/// picture first and set [`Self::image`] (`stencil_ui::picture::copy`).
	pub svg_image: Option<SvgImage>,
	/// File paths (macOS, Windows).
	pub files:     Vec<PathBuf>,
	/// Raw flavors by type name, in order: a UTI on Apple hosts
	/// (`com.apple.drawing`), a registered clipboard format name on
	/// Windows, a MIME type on Linux and the web. Writes put them beside
	/// the standard flavors (on the same pasteboard item on Apple hosts);
	/// a host's standard read ([`Clipboard::data`]) leaves them empty: read
	/// them with [`Clipboard::flavors`].
	pub custom:    Vec<(String, Vec<u8>)>,
}

impl ClipboardData {
	/// Whether no flavor is present.
	pub const fn is_empty(&self) -> bool {
		self.text.is_none()
			&& self.html.is_none()
			&& self.image.is_none()
			&& self.svg_image.is_none()
			&& self.files.is_empty()
			&& self.custom.is_empty()
	}

	/// The raw flavors of `types` among [`Self::custom`], in its order (the
	/// first of each type): what [`Clipboard::flavors`] answers for a
	/// clipboard holding this data.
	pub fn flavors(&self, types: &[&str]) -> Vec<(String, Vec<u8>)> {
		let mut found: Vec<(String, Vec<u8>)> = Vec::new();
		for (kind, bytes) in &self.custom {
			if types.contains(&kind.as_str()) && !found.iter().any(|(k, _)| k == kind) {
				found.push((kind.clone(), bytes.clone()));
			}
		}
		found
	}

	/// The distinct types of [`Self::custom`], in order.
	pub fn custom_types(&self) -> Vec<String> {
		let mut types: Vec<String> = Vec::new();
		for (kind, _) in &self.custom {
			if !types.contains(kind) {
				types.push(kind.clone());
			}
		}
		types
	}
}

/// A standalone SVG document for the web host to draw as the clipboard's
/// image ([`ClipboardData::svg_image`]).
#[derive(Clone, Debug, PartialEq)]
pub struct SvgImage {
	/// The document, its background and `currentColor` written in.
	pub svg:    String,
	/// Width in pixels the document is stretched over.
	pub width:  u32,
	/// Height in pixels the document is stretched over.
	pub height: u32,
	/// Pixels per point of the drawn image ([`Image::scale`]).
	pub scale:  f64,
}

/// The clipboard a paste reads, on demand.
///
/// The host's in a window (`stencil-platform`'s `Host`), the headless one
/// ([`ClipboardData`]) in a headless session. `stencil-window`'s
/// `Doc::paste` and the documents it
/// hands the clipboard to read it.
pub trait Clipboard {
	/// The plain text alone, for a paste that takes nothing else.
	fn text(&self) -> Option<String>;
	/// The standard flavors: text, HTML, image and files
	/// ([`ClipboardData::custom`] stays empty; read raw flavors with
	/// [`Clipboard::flavors`]).
	fn data(&self) -> ClipboardData;
	/// The standard flavors with the image left `None` ([`ClipboardData`]).
	/// A paste that hands the picture on as it was copied reads this and
	/// decodes the image ([`Clipboard::data`]) only when no copied flavor is
	/// one programs read; elsewhere the decode is skipped the same way. The
	/// default reads [`Self::data`] and drops the image.
	fn data_undecoded(&self) -> ClipboardData {
		ClipboardData { image: None, ..self.data() }
	}
	/// The type names present, distinct, in clipboard order (for prefixed
	/// families such as `com.apple.freeform.CRLAsset.*`).
	fn types(&self) -> Vec<String>;
	/// The raw bytes of each of `types` present, in clipboard order (the
	/// first of each type).
	fn flavors(&self, types: &[&str]) -> Vec<(String, Vec<u8>)>;
	/// A reader of this same clipboard for a worker thread, where reading it
	/// can wait on another app: the system clipboard, whose owner hands its
	/// data over on request (promised or delayed flavors, another X11 or
	/// Wayland client's selection), so a slow or hung owner holds a read for
	/// seconds. A paste reads it there, never on the UI thread, and lands
	/// what it read once the read finishes. `None` (the default): an
	/// in-memory clipboard (the headless one, data already read), read where
	/// it is.
	fn detach(&self) -> Option<Box<dyn Clipboard + Send>> {
		None
	}
	/// Whether this is the primary selection, which a middle click pastes:
	/// one without text pastes nothing, and one read after focus moved on is
	/// dropped.
	fn is_primary(&self) -> bool {
		false
	}
}

/// Clipboard contents held in memory (the headless clipboard): its raw
/// flavors are [`ClipboardData::custom`], whose types are the only ones
/// [`Clipboard::types`] names.
impl Clipboard for ClipboardData {
	fn text(&self) -> Option<String> {
		self.text.clone()
	}

	fn data(&self) -> ClipboardData {
		Self { custom: Vec::new(), ..self.clone() }
	}

	fn data_undecoded(&self) -> ClipboardData {
		Self {
			text:      self.text.clone(),
			html:      self.html.clone(),
			image:     None,
			svg_image: None,
			files:     self.files.clone(),
			custom:    Vec::new(),
		}
	}

	fn types(&self) -> Vec<String> {
		self.custom_types()
	}

	fn flavors(&self, types: &[&str]) -> Vec<(String, Vec<u8>)> {
		Self::flavors(self, types)
	}
}
