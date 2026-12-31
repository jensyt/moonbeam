//! # Assets Module
//!
//! This module provides the `get_asset` utility for serving static files from the file system.
//!
//! Moonbeam's asset serving is designed to be secure and efficient, with built-in:
//! - **Path Sanitization**: Splits raw URL paths before decoding each segment, rejecting
//!   traversal segments and encoded separators.
//! - **ETag Generation**: Uses file modification time to generate stable hashes.
//! - **MIME Type Detection**: Comprehensive support for common file extensions.
//! - **Caching**: Supports `If-None-Match` for `304 Not Modified` responses.

use crate::{Response, http::path::PathIterator};
use std::{
	fs::File,
	hash::{DefaultHasher, Hasher},
	path::{Component, Path, PathBuf},
	time::SystemTime,
};

/// Serves a static asset from the file system.
///
/// This function attempts to serve a file from the `root` directory matching the given `path`.
/// It handles:
/// - Path normalization and sanitization (preventing directory traversal)
/// - ETag generation and validation (handling `If-None-Match` for 304 Not Modified)
/// - Content-Type detection based on file extension
///
/// # Arguments
///
/// * `path` - The raw URL path of the asset to serve (e.g., `/css/style.css` or a raw
///   rest-parameter value). Percent-encoded segments are decoded individually; unsafe
///   segments such as `.`, `..`, encoded separators, or NUL bytes are rejected.
/// * `etag` - The value of the `If-None-Match` header from the request, if present.
/// * `root` - The root directory to serve assets from.
///
/// # Returns
///
/// Returns a `Future` that resolves to a `Response` which can be:
/// - `200 OK` with the file body and correct `Content-Type`.
/// - `304 Not Modified` if the ETag matches.
/// - `404 Not Found` if the file doesn't exist or is outside the root.
/// - `500 Internal Server Error` if file access fails.
///
/// # Example
/// ```
/// use moonbeam::{Request, Response, Spawner, server, assets::get_asset};
///
/// #[server(FileServer)]
/// async fn serve(req: Request, _spawner: Spawner<'_>) -> Response {
///     let etag = req.find_header("If-None-Match");
///     get_asset(req.path, etag, "./public").await
/// }
/// ```
#[cfg_attr(docsrs, doc(cfg(feature = "assets")))]
pub fn get_asset(
	path: &str,
	etag: Option<&[u8]>,
	root: impl AsRef<Path>,
) -> impl Future<Output = Response<'static>> {
	let root = root.as_ref().to_path_buf();
	let path = decode_asset_path(path);
	let etag = etag.map(|e| e.to_vec());

	async move {
		let r = blocking::unblock(move || {
			let root = match root.canonicalize() {
				Ok(p) => p,
				Err(_) => return GetAssetResult::InternalServerError,
			};

			let path = match path {
				Some(path) => path,
				None => return GetAssetResult::NotFound,
			};

			let path = match root.join(&path).canonicalize() {
				Ok(p) => p,
				Err(_) => return GetAssetResult::NotFound,
			};

			if !path.starts_with(&root) || !path.is_file() {
				return GetAssetResult::NotFound;
			}

			let metadata = match path.metadata() {
				Ok(m) => m,
				Err(_) => return GetAssetResult::InternalServerError,
			};

			let tag = make_etag(&metadata);
			let ext = get_mime_type(&path);

			if let Some(req_etag) = etag
				&& let Some(ref t) = tag
				&& req_etag == t.as_bytes()
			{
				return GetAssetResult::NotModified {
					mime_type: ext,
					etag: tag.unwrap(),
				};
			}

			// Small file optimization: read immediately if < 16KB
			if metadata.len() < 16 * 1024
				&& let Ok(data) = std::fs::read(&path)
			{
				return GetAssetResult::Ok {
					mime_type: ext,
					etag: tag,
					data: GetAssetBodyType::Immediate(data),
				};
			}

			let file = match File::open(path) {
				Ok(f) => f,
				Err(_) => return GetAssetResult::InternalServerError,
			};
			GetAssetResult::Ok {
				mime_type: ext,
				etag: tag,
				data: GetAssetBodyType::Stream(file),
			}
		})
		.await;

		match r {
			GetAssetResult::NotFound => Response::not_found(),
			GetAssetResult::InternalServerError => Response::internal_server_error(),
			GetAssetResult::NotModified { mime_type, etag } => {
				Response::not_modified(mime_type).with_header("ETag", etag)
			}
			GetAssetResult::Ok {
				mime_type,
				etag,
				data,
			} => {
				let mut resp = match data {
					GetAssetBodyType::Immediate(data) => Response::new_with_body(data, mime_type),
					GetAssetBodyType::Stream(data) => Response::new_with_body(data, mime_type),
				};
				if let Some(tag) = etag {
					resp = resp.with_header("ETag", tag);
				}
				resp
			}
		}
	}
}

/// Decodes a raw URL path into a safe relative filesystem path.
///
/// The raw path is split before percent-decoding so encoded slashes stay inside their
/// segment and can be rejected instead of being treated as path separators. Any segment
/// that decodes to a traversal component, separator, NUL byte, or non-normal path
/// component causes the whole path to be rejected.
fn decode_asset_path(path: &str) -> Option<PathBuf> {
	let mut relative = PathBuf::new();

	for segment in PathIterator::new(path) {
		if segment.is_empty() {
			continue;
		}

		if segment.chars().any(|c| matches!(c, '/' | '\\' | '\0')) {
			return None;
		}

		let candidate = Path::new(segment.as_ref());
		let mut components = candidate.components();
		match (components.next(), components.next()) {
			(Some(Component::Normal(_)), None) => relative.push(candidate),
			_ => return None,
		}
	}

	Some(relative)
}

enum GetAssetBodyType {
	Immediate(Vec<u8>),
	Stream(File),
}

// Response is !Send, so we use this enum to pass the result back from the worker thread
enum GetAssetResult {
	NotFound,
	InternalServerError,
	NotModified {
		mime_type: Option<&'static str>,
		etag: String,
	},
	Ok {
		mime_type: Option<&'static str>,
		etag: Option<String>,
		data: GetAssetBodyType,
	},
}

fn make_etag(metadata: &std::fs::Metadata) -> Option<String> {
	let modified = metadata.modified().ok()?;
	let modified = match modified.duration_since(SystemTime::UNIX_EPOCH) {
		Ok(d) => d,
		Err(e) => e.duration(),
	};
	let mut hasher = DefaultHasher::new();
	hasher.write_u64(modified.as_secs());
	hasher.write_u32(modified.subsec_nanos());

	Some(format!("\"{:x}\"", hasher.finish()))
}

/// Returns the MIME type for a given file path based on its extension.
///
/// # Arguments
///
/// * `path` - The path to the file.
///
/// # Returns
///
/// Returns `Some(mime_type)` if the extension is recognized, or `None` otherwise.
#[cfg_attr(docsrs, doc(cfg(feature = "assets")))]
pub fn get_mime_type<P>(path: &P) -> Option<&'static str>
where
	P: AsRef<Path> + ?Sized,
{
	let ext = path.as_ref().extension()?.to_str()?;
	let ext_lower = ext.to_lowercase();

	match ext_lower.as_str() {
		// Text files
		"txt" => Some("text/plain"),
		"html" | "htm" => Some("text/html"),
		"css" => Some("text/css"),
		"js" | "mjs" => Some("text/javascript"),
		"csv" => Some("text/csv"),
		"xml" => Some("text/xml"),
		"md" | "markdown" => Some("text/markdown"),
		"rtf" => Some("application/rtf"),
		"tex" => Some("application/x-tex"),

		// Image files
		"jpg" | "jpeg" => Some("image/jpeg"),
		"png" => Some("image/png"),
		"apng" => Some("image/apng"),
		"gif" => Some("image/gif"),
		"svg" => Some("image/svg+xml"),
		"webp" => Some("image/webp"),
		"bmp" => Some("image/bmp"),
		"tif" | "tiff" => Some("image/tiff"),
		"ico" => Some("image/x-icon"),
		"heic" | "heif" => Some("image/heif"),
		"avif" => Some("image/avif"),

		// Audio files
		"mp3" => Some("audio/mpeg"),
		"wav" => Some("audio/wav"),
		"ogg" | "oga" => Some("audio/ogg"),
		"weba" => Some("audio/webm"),
		"aac" => Some("audio/aac"),
		"flac" => Some("audio/flac"),
		"m4a" => Some("audio/mp4"),
		"opus" => Some("audio/opus"),

		// Video files
		"mp4" | "m4v" => Some("video/mp4"),
		"mpeg" | "mpg" => Some("video/mpeg"),
		"webm" => Some("video/webm"),
		"ogv" => Some("video/ogg"),
		"avi" => Some("video/x-msvideo"),
		"mov" | "qt" => Some("video/quicktime"),
		"mkv" => Some("video/x-matroska"),
		"flv" => Some("video/x-flv"),
		"wmv" => Some("video/x-ms-wmv"),

		// Application files
		"pdf" => Some("application/pdf"),
		"zip" => Some("application/zip"),
		"rar" => Some("application/x-rar-compressed"),
		"json" => Some("application/json"),
		"jsonld" => Some("application/ld+json"),
		"doc" => Some("application/msword"),
		"docx" => Some("application/vnd.openxmlformats-officedocument.wordprocessingml.document"),
		"xls" => Some("application/vnd.ms-excel"),
		"xlsx" => Some("application/vnd.openxmlformats-officedocument.spreadsheetml.sheet"),
		"ppt" => Some("application/vnd.ms-powerpoint"),
		"pptx" => Some("application/vnd.openxmlformats-officedocument.presentationml.presentation"),
		"7z" => Some("application/x-7z-compressed"),
		"tar" => Some("application/x-tar"),
		"gz" | "gzip" => Some("application/gzip"),
		"bz" | "bz2" => Some("application/x-bzip2"),
		"apk" => Some("application/vnd.android.package-archive"),
		"jar" => Some("application/java-archive"),
		"war" => Some("application/java-archive"),
		"exe" => Some("application/x-msdownload"),
		"dmg" => Some("application/x-apple-diskimage"),
		"deb" => Some("application/x-debian-package"),
		"rpm" => Some("application/x-rpm"),
		"bin" | "dll" | "so" => Some("application/octet-stream"),
		"wasm" => Some("application/wasm"),
		"sh" => Some("application/x-sh"),
		"sql" => Some("application/sql"),
		"yaml" | "yml" => Some("application/x-yaml"),
		"toml" => Some("application/toml"),

		// Font files
		"woff" => Some("font/woff"),
		"woff2" => Some("font/woff2"),
		"ttf" => Some("font/ttf"),
		"otf" => Some("font/otf"),

		// Unknown extension
		_ => None,
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn test_common_extensions() {
		assert_eq!(get_mime_type(Path::new("index.html")), Some("text/html"));
		assert_eq!(get_mime_type(Path::new("photo.jpg")), Some("image/jpeg"));
		assert_eq!(
			get_mime_type(Path::new("document.pdf")),
			Some("application/pdf")
		);
		assert_eq!(get_mime_type(Path::new("song.mp3")), Some("audio/mpeg"));
	}

	#[test]
	fn test_case_insensitive() {
		assert_eq!(get_mime_type(Path::new("file.HTML")), Some("text/html"));
		assert_eq!(get_mime_type(Path::new("image.JpG")), Some("image/jpeg"));
	}

	#[test]
	fn test_unknown_extension() {
		assert_eq!(get_mime_type(Path::new("file.unknown")), None);
	}

	#[test]
	fn test_no_extension() {
		assert_eq!(get_mime_type(Path::new("README")), None);
	}

	#[test]
	fn test_with_directory() {
		assert_eq!(
			get_mime_type(Path::new("/path/to/file.json")),
			Some("application/json")
		);
	}

	#[test]
	fn test_decode_asset_path() {
		let expected = PathBuf::from("css").join("style.css");
		assert_eq!(decode_asset_path("/css/style.css"), Some(expected.clone()));
		assert_eq!(decode_asset_path("css/style.css"), Some(expected.clone()));
		assert_eq!(decode_asset_path("css//style.css"), Some(expected.clone()));
		assert_eq!(decode_asset_path("css/%73tyle.css"), Some(expected));

		assert_eq!(
			decode_asset_path("/caf%C3%A9/hello%20world.txt"),
			Some(PathBuf::from("café").join("hello world.txt"))
		);
		assert_eq!(
			decode_asset_path("css/100%25.txt"),
			Some(PathBuf::from("css").join("100%.txt"))
		);
	}

	#[test]
	fn test_decode_asset_path_rejects_unsafe_segments() {
		assert_eq!(decode_asset_path("css/../style.css"), None);
		assert_eq!(decode_asset_path("css/%2e%2e/style.css"), None);
		assert_eq!(decode_asset_path("css/%2e/style.css"), None);
		assert_eq!(decode_asset_path("css/./style.css"), None);
		assert_eq!(decode_asset_path("css/a%2Fb"), None);
		assert_eq!(decode_asset_path("css/a%5Cb"), None);
		assert_eq!(decode_asset_path("css/a%00b"), None);
	}
}
