//! # HTTP Module
//!
//! This module provides the fundamental types and utilities for HTTP/1.1 communication
//! in Moonbeam.
//!
//! It includes:
//! - `Request`: Represents an incoming HTTP request.
//! - `Response`: Represents an outgoing HTTP response.
//! - `Body`: Represents the request or response body (either in-memory or streamed).
//! - `Headers`: A collection of HTTP headers.
//! - `Cookies`: Helper for parsing request cookies (via `Request::cookies()`).
//! - `Params`: Helper for parsing URL query parameters (via `Request::params()`).
//!
//! The HTTP types are designed to be efficient and ergonomic, using `Cow` and slices
//! where possible to minimize allocations.

use async_stream::{AsyncStreamFn, AsyncStreamWriter};
use cookies::Cookies;
use futures_lite::AsyncRead;
pub use httparse::Header;
use httparse::Request as RawRequest;
use params::Params;
use path::PathIterator;
use std::{
	borrow::Cow, convert::Infallible, fmt::Debug, future::Future, io::Read, ops::Index, pin::Pin,
};

pub mod async_stream;
pub mod cookies;
pub mod params;
pub mod path;
pub mod percent_decode;
pub mod sse;

/// Returns the canonical reason phrase for a given HTTP status code.
///
/// # Example
/// ```
/// use moonbeam::http::canonical_reason;
///
/// assert_eq!(canonical_reason(200), "OK");
/// assert_eq!(canonical_reason(404), "Not Found");
/// ```
pub fn canonical_reason(code: u16) -> &'static str {
	match code {
		200 => "OK",
		204 => "No Content",
		304 => "Not Modified",
		307 => "Temporary Redirect",
		400 => "Bad Request",
		401 => "Unauthorized",
		403 => "Forbidden",
		404 => "Not Found",
		405 => "Method Not Allowed",
		408 => "Request Timeout",
		413 => "Content Too Large",
		431 => "Request Header Fields Too Large",
		500 => "Internal Server Error",
		_ => "",
	}
}

/// Represents an HTTP request.
///
/// # Example
/// ```
/// use moonbeam::http::{Request, Body};
/// use httparse::Header;
///
/// let headers = [Header { name: "Host", value: b"localhost" }];
/// let req = Request::new("GET", "/", &headers, b"");
///
/// assert_eq!(req.method, "GET");
/// assert_eq!(req.path, "/");
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Request<'headers, 'buf> {
	/// The HTTP method (e.g., "GET", "POST").
	pub method: &'buf str,
	/// The request path (e.g., "/index.html").
	pub path: &'buf str,
	/// The query string (e.g., "?key=value").
	pub query: Option<&'buf str>,
	/// The HTTP version (0 for 1.0, 1 for 1.1).
	pub version: u8,
	/// The request headers.
	pub headers: &'headers [Header<'buf>],
	/// The request body.
	pub body: &'buf [u8],
}

impl<'headers, 'buf> Request<'headers, 'buf> {
	/// Creates a new `Request` from a raw `httparse::Request`.
	pub fn new_from_raw(raw: RawRequest<'headers, 'buf>, body: &'buf [u8]) -> Self {
		let raw_path = raw.path.unwrap();
		let mut path = raw_path.split('?');
		Self {
			method: raw.method.unwrap(),
			path: path.next().unwrap_or(raw_path),
			query: path.next(),
			version: raw.version.unwrap(),
			headers: raw.headers,
			body,
		}
	}

	/// Creates a new `Request`.
	pub fn new(
		method: &'buf str,
		path: &'buf str,
		headers: &'headers [Header<'buf>],
		body: &'buf [u8],
	) -> Self {
		let mut spath = path.split('?');
		Self {
			method,
			path: spath.next().unwrap_or(path),
			query: spath.next(),
			version: 1,
			headers,
			body,
		}
	}

	/// Finds a header by name.
	#[inline]
	pub fn find_header(&self, name: &str) -> Option<&'buf [u8]> {
		self.headers
			.iter()
			.find(|h| h.name.eq_ignore_ascii_case(name))
			.map(|h| h.value)
	}

	/// Returns a helper to parse cookies from the request.
	#[inline]
	pub fn cookies(&self) -> Cookies<'buf> {
		Cookies::new(self.find_header("Cookie"))
	}

	/// Returns a helper to parse query parameters from the request URL.
	///
	/// The query parameters are URL-decoded, including converting '+' to space.
	#[inline]
	pub fn params(&self) -> Params<'buf> {
		Params::new(self.query.unwrap_or(""))
	}

	/// Returns an iterator over the percent-decoded path segments, excluding query parameters.
	#[inline]
	pub fn url(&self) -> PathIterator<'buf> {
		PathIterator::new(self.path)
	}
}

/// Represents the collection of HTTP headers.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Headers {
	inner: Vec<(Cow<'static, str>, Cow<'static, str>)>,
}

impl Headers {
	/// Creates a new empty headers collection.
	#[inline]
	pub fn new() -> Self {
		Self::default()
	}

	/// Adds a header.
	#[inline]
	pub fn push(
		&mut self,
		name: impl Into<Cow<'static, str>>,
		value: impl Into<Cow<'static, str>>,
	) {
		self.inner.push((name.into(), value.into()));
	}

	/// Iterates over the headers.
	#[inline]
	pub fn iter(&self) -> impl Iterator<Item = (&str, &str)> {
		self.inner.iter().map(|(k, v)| (k.as_ref(), v.as_ref()))
	}

	/// Retains only the elements specified by the predicate.
	#[inline]
	pub fn retain<F>(&mut self, mut f: F)
	where
		F: FnMut(&str, &str) -> bool,
	{
		self.inner.retain(|(k, v)| f(k, v));
	}

	/// Returns the number of headers.
	#[inline]
	pub fn len(&self) -> usize {
		self.inner.len()
	}

	/// Returns true if there are no headers.
	#[inline]
	pub fn is_empty(&self) -> bool {
		self.inner.is_empty()
	}
}

impl Index<usize> for Headers {
	type Output = (Cow<'static, str>, Cow<'static, str>);

	fn index(&self, index: usize) -> &Self::Output {
		&self.inner[index]
	}
}

/// Represents an HTTP response.
///
/// # Example
/// ```
/// use moonbeam::http::{Response, Body};
///
/// let resp = Response::ok().with_body("Hello", Body::TEXT);
/// assert_eq!(resp.status, 200);
/// ```
#[derive(Debug)]
pub struct Response<'a> {
	/// The HTTP status code (e.g., 200, 404).
	pub status: u16,
	/// The response headers.
	pub headers: Headers,
	/// The response body.
	pub body: Option<Body<'a>>,
}

impl<'a> Response<'a> {
	/// Creates a new response with the given status code.
	#[inline]
	pub fn new_with_code(status: u16) -> Self {
		Self {
			status,
			headers: Headers::new(),
			body: None,
		}
	}

	/// Creates a new response with a body and optional content type.
	pub fn new_with_body(
		body: impl Into<Body<'a>>,
		content_type: Option<impl Into<Cow<'static, str>>>,
	) -> Self {
		let headers = if let Some(content_type) = content_type {
			Headers {
				inner: vec![("Content-Type".into(), content_type.into())],
			}
		} else {
			Headers::new()
		};
		Self {
			status: 200,
			headers,
			body: Some(body.into()),
		}
	}

	/// Creates a new response configured for SSE streaming using the given async function.
	///
	/// # Example
	///
	/// ```
	/// use moonbeam::http::sse::SseEvent;
	/// use moonbeam::Response;
	///
	/// let response = Response::new_from_sse_fn(async |mut writer| {
	///     writer.write_string(
	///         SseEvent::new()
	///             .with_event("ping")
	///             .with_data("test")
	///     ).await;
	/// });
	/// ```
	#[inline]
	pub fn new_from_sse_fn<S, F>(sse_fn: S) -> Self
	where
		S: FnOnce(AsyncStreamWriter) -> F,
		F: Future<Output = ()> + 'a,
	{
		let headers = Headers {
			inner: vec![
				("Content-Type".into(), "text/event-stream".into()),
				("Cache-Control".into(), "no-cache".into()),
				("X-Accel-Buffering".into(), "no".into()),
				("Content-Encoding".into(), "identity".into()),
			],
		};
		Self {
			status: 200,
			headers,
			body: Some(Body::from_stream_fn(sse_fn)),
		}
	}

	/// 204 No Content
	#[inline]
	pub fn empty() -> Self {
		Self::new_with_code(204)
	}

	/// 200 OK
	#[inline]
	pub fn ok() -> Self {
		Self::new_with_code(200)
	}

	/// 304 Not Modified
	#[inline]
	pub fn not_modified(content_type: Option<impl Into<Cow<'static, str>>>) -> Self {
		let mut resp = Self::new_with_code(304);
		if let Some(ct) = content_type {
			resp.set_header("Content-Type", ct);
		}
		resp
	}

	/// 307 Temporary Redirect
	///
	/// Sets the `Location` header to the given location.
	#[inline]
	pub fn temporary_redirect(location: impl Into<Cow<'static, str>>) -> Self {
		Self::new_with_code(307).with_header("Location", location)
	}

	/// 404 Not Found
	#[inline]
	pub fn not_found() -> Self {
		Self::new_with_code(404)
	}

	/// 405 Method Not Allowed
	#[inline]
	pub fn method_not_allowed() -> Self {
		Self::new_with_code(405)
	}

	/// 500 Internal Server Error
	#[inline]
	pub fn internal_server_error() -> Self {
		Self::new_with_code(500)
	}

	/// 400 Bad Request
	#[inline]
	pub fn bad_request() -> Self {
		Self::new_with_code(400)
	}

	/// 401 Unauthorized
	#[inline]
	pub fn unauthorized() -> Self {
		Self::new_with_code(401)
	}

	/// 403 Forbidden
	#[inline]
	pub fn forbidden() -> Self {
		Self::new_with_code(403)
	}

	/// 408 Request Timeout
	#[inline]
	pub fn request_timeout() -> Self {
		Self::new_with_code(408)
	}

	/// 413 Content Too Large
	#[inline]
	pub fn content_too_large() -> Self {
		Self::new_with_code(413)
	}

	/// 431 Request Header Fields Too Large
	#[inline]
	pub fn headers_too_large() -> Self {
		Self::new_with_code(431)
	}

	/// Sets the response body and optionally the Content-Type header.
	///
	/// This overwrites the body and `Content-Type` header if they already exist.
	#[inline]
	pub fn with_body(
		mut self,
		body: impl Into<Body<'a>>,
		content_type: Option<impl Into<Cow<'static, str>>>,
	) -> Self {
		match content_type {
			Some(v) => {
				self.set_header("Content-Type", v);
			}
			None => {
				self.headers
					.retain(|n, _| !n.eq_ignore_ascii_case("Content-Type"));
			}
		}
		self.body = Some(body.into());
		self
	}

	/// Adds a header if it doesn't already exist.
	#[inline]
	pub fn with_header(
		mut self,
		name: impl Into<Cow<'static, str>>,
		value: impl Into<Cow<'static, str>>,
	) -> Self {
		let name = name.into();
		if !self
			.headers
			.iter()
			.any(|(n, _)| n.eq_ignore_ascii_case(name.as_ref()))
		{
			self.headers.push(name, value);
		}
		self
	}

	/// Sets a header, replacing any existing value. Returns the old value if it existed.
	///
	/// If multiple headers with the same name exist, they are all removed and replaced
	/// by the new single header. The value of the first removed header is returned.
	pub fn set_header(
		&mut self,
		name: impl Into<Cow<'static, str>>,
		value: impl Into<Cow<'static, str>>,
	) -> Option<Cow<'static, str>> {
		let name = name.into();
		let old_value = self
			.headers
			.inner
			.iter()
			.find(|(n, _)| n.eq_ignore_ascii_case(name.as_ref()))
			.map(|(_, v)| v.clone());

		if old_value.is_some() {
			self.headers
				.retain(|n, _| !n.eq_ignore_ascii_case(name.as_ref()));
		}

		self.headers.push(name, value);
		old_value
	}
}

impl From<()> for Response<'_> {
	fn from(_: ()) -> Response<'static> {
		Response::empty()
	}
}

impl<'a> From<Body<'a>> for Response<'a> {
	fn from(body: Body<'a>) -> Response<'a> {
		Response::new_with_body(body, Body::DEFAULT_CONTENT_TYPE)
	}
}

impl<'a> From<(Body<'a>, &'static str)> for Response<'a> {
	fn from((body, content_type): (Body<'a>, &'static str)) -> Response<'a> {
		Response::new_with_body(body, Some(content_type))
	}
}

impl<'a> From<(Body<'a>, Option<&'static str>)> for Response<'a> {
	fn from((body, content_type): (Body<'a>, Option<&'static str>)) -> Response<'a> {
		Response::new_with_body(body, content_type)
	}
}

impl<'a> From<(Body<'a>, String)> for Response<'a> {
	fn from((body, content_type): (Body<'a>, String)) -> Response<'a> {
		Response::new_with_body(body, Some(content_type))
	}
}

impl<'a> From<(Body<'a>, Option<String>)> for Response<'a> {
	fn from((body, content_type): (Body<'a>, Option<String>)) -> Response<'a> {
		Response::new_with_body(body, content_type)
	}
}

impl<'a, T: Into<Response<'a>>> From<Option<T>> for Response<'a> {
	fn from(val: Option<T>) -> Response<'a> {
		match val {
			Some(val) => val.into(),
			None => Response::not_found(),
		}
	}
}

impl<'a, T: Into<Response<'a>>, E: Into<Response<'a>>> From<Result<T, E>> for Response<'a> {
	fn from(val: Result<T, E>) -> Response<'a> {
		match val {
			Ok(val) => val.into(),
			Err(err) => err.into(),
		}
	}
}

impl From<Infallible> for Response<'_> {
	fn from(_: Infallible) -> Response<'static> {
		unreachable!("Infallible cannot be converted to Response")
	}
}

/// Represents the body of an HTTP response.
///
/// # Example
/// ```
/// use moonbeam::http::Body;
///
/// let body = Body::from("Hello");
/// ```
pub enum Body<'a> {
	/// In-memory body data.
	Immediate(Vec<u8>),
	/// A streaming body from a `Read` source.
	Stream {
		/// The underlying stream of data.
		data: Box<dyn Read + Send + 'static>,
		/// The length of the body, if known.
		len: Option<u64>,
	},
	/// A streaming body from an `AsyncRead` source.
	AsyncStream {
		/// The underlying async stream of data.
		data: Pin<Box<dyn AsyncRead + 'a>>,
		/// The length of the body, if known.
		len: Option<u64>,
	},
}

impl<'a> Body<'a> {
	/// Content-Type for HTML.
	pub const HTML: Option<&'static str> = Some("text/html; charset=utf-8");
	/// Content-Type for JSON.
	pub const JSON: Option<&'static str> = Some("application/json");
	/// Content-Type for Text.
	pub const TEXT: Option<&'static str> = Some("text/plain; charset=utf-8");
	/// Content-Type for SSE Event Stream.
	pub const SSE: Option<&'static str> = Some("text/event-stream");
	/// Default Content-Type.
	pub const DEFAULT_CONTENT_TYPE: Option<&'static str> = None;

	/// Creates a body from a vector.
	pub fn from_vec(data: impl Into<Vec<u8>>) -> Self {
		Self::Immediate(data.into())
	}

	/// Creates a streaming body from an asynchronous data source.
	pub fn from_async_read<R>(reader: R, len: Option<u64>) -> Self
	where
		R: AsyncRead + 'a,
	{
		Body::AsyncStream {
			data: Box::pin(reader),
			len,
		}
	}

	/// Creates a streaming body from an async function.
	pub fn from_stream_fn<S, F>(stream_fn: S) -> Self
	where
		S: FnOnce(AsyncStreamWriter) -> F,
		F: Future<Output = ()> + 'a,
	{
		Self::from_async_read(AsyncStreamFn::new(stream_fn), None)
	}

	/// Returns the length of the body if known.
	#[allow(clippy::len_without_is_empty)]
	pub fn len(&self) -> Option<u64> {
		match self {
			Body::Immediate(data) => Some(data.len() as u64),
			Body::Stream { len, .. } => *len,
			Body::AsyncStream { len, .. } => *len,
		}
	}
}

impl From<Vec<u8>> for Body<'_> {
	fn from(data: Vec<u8>) -> Self {
		Body::Immediate(data)
	}
}

impl From<String> for Body<'_> {
	fn from(data: String) -> Self {
		Body::Immediate(data.into_bytes())
	}
}

impl From<&str> for Body<'_> {
	fn from(data: &str) -> Self {
		Body::Immediate(data.as_bytes().to_vec())
	}
}

impl From<&[u8]> for Body<'_> {
	fn from(data: &[u8]) -> Self {
		Body::Immediate(data.to_vec())
	}
}

impl From<Box<[u8]>> for Body<'_> {
	fn from(data: Box<[u8]>) -> Self {
		Body::Immediate(data.into())
	}
}

impl From<std::fs::File> for Body<'_> {
	fn from(file: std::fs::File) -> Self {
		let len = file.metadata().map(|meta| meta.len()).ok();
		Body::Stream {
			data: Box::new(file),
			len,
		}
	}
}

impl Debug for Body<'_> {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		match self {
			Self::Immediate(v) => write!(f, "Body(Immediate, len={})", v.len()),
			Self::Stream { data: _, len } => write!(f, "Body(Stream, len={len:?})"),
			Self::AsyncStream { data: _, len } => write!(f, "Body(AsyncStream, len={len:?})"),
		}
	}
}

/// A trait for extracting data from an HTTP request.
pub trait FromRequest<'headers, 'buf, 'state, State>: Sized {
	/// The error type returned if extraction fails.
	type Error: Into<Response<'static>>;

	/// Extracts data from the request.
	fn from_request(
		req: Request<'headers, 'buf>,
		state: &'state State,
	) -> impl Future<Output = Result<Self, Self::Error>>;
}

/// A trait for extractors that only need the raw request body.
pub trait FromBody<'buf>: Sized {
	/// The error type returned if extraction fails.
	type Error: Into<Response<'static>>;

	/// Extracts data from the raw body bytes.
	fn from_body(body: &'buf [u8]) -> Result<Self, Self::Error>;
}

/// A trait for extractors that only need the application state.
pub trait FromState<'state, State>: Sized {
	/// The error type returned if extraction fails.
	type Error: Into<Response<'static>>;

	/// Extracts data from the application state.
	fn from_state(state: &'state State) -> Result<Self, Self::Error>;
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn test_response_add_header() {
		let response = Response {
			status: 200,
			headers: Headers::new(),
			body: None,
		};

		let response = response.with_header("Content-Type", "text/html");
		assert_eq!(response.headers.len(), 1);
		assert_eq!(response.headers[0].0, "Content-Type");
		assert_eq!(response.headers[0].1, "text/html");

		// Adding same header should not duplicate
		let response = response.with_header("content-type", "application/json");
		assert_eq!(response.headers.len(), 1);
		assert_eq!(response.headers[0].0, "Content-Type");
		assert_eq!(response.headers[0].1, "text/html");

		// Adding different header should work
		let response = response.with_header("X-Custom", "value");
		assert_eq!(response.headers.len(), 2);
	}

	#[test]
	fn test_response_set_header() {
		let mut response = Response {
			status: 200,
			headers: Headers {
				inner: vec![("Content-Type".into(), "text/html".into())],
			},
			body: None,
		};

		// Setting existing header should replace
		let old_value = response.set_header("Content-Type", "application/json");
		assert_eq!(old_value, Some(Cow::Borrowed("text/html")));
		assert_eq!(response.headers[0].1, "application/json");

		// Setting new header should add
		let old_value = response.set_header("X-New", "new-value");
		assert_eq!(old_value, None);
		assert_eq!(response.headers.len(), 2);
	}

	#[test]
	fn test_response_set_header_removes_duplicates() {
		let mut response = Response {
			status: 200,
			headers: Headers {
				inner: vec![
					("X-Custom".into(), "v1".into()),
					("X-Custom".into(), "v2".into()),
				],
			},
			body: None,
		};

		let old_value = response.set_header("X-Custom", "v3");
		assert_eq!(old_value, Some(Cow::Borrowed("v1")));
		assert_eq!(response.headers.len(), 1);
		assert_eq!(response.headers[0].0, "X-Custom");
		assert_eq!(response.headers[0].1, "v3");
	}

	#[test]
	fn test_request_find_header() {
		let headers = [
			Header {
				name: "Content-Type",
				value: b"text/plain",
			},
			Header {
				name: "X-Custom",
				value: b"custom",
			},
		];
		let req = Request::new("GET", "/", &headers, &[]);

		assert_eq!(
			req.find_header("Content-Type"),
			Some(b"text/plain" as &[u8])
		);
		assert_eq!(
			req.find_header("content-type"),
			Some(b"text/plain" as &[u8])
		);
		assert_eq!(req.find_header("X-Custom"), Some(b"custom" as &[u8]));
		assert_eq!(req.find_header("x-custom"), Some(b"custom" as &[u8]));
		assert_eq!(req.find_header("NotFound"), None);
	}

	#[test]
	fn test_request_path() {
		let headers = [];
		let req = Request::new("GET", "/path?query=1", &headers, &[]);
		assert_eq!(req.path, "/path");

		let req = Request::new("GET", "/path", &headers, &[]);
		assert_eq!(req.path, "/path");

		let req = Request::new("GET", "/path%20space", &headers, &[]);
		assert_eq!(req.path, "/path%20space");

		let req = Request::new("GET", "/path+plus", &headers, &[]);
		assert_eq!(req.path, "/path+plus");

		let req = Request::new("GET", "/path/to/somewhere", &headers, &[]);
		assert_eq!(req.path, "/path/to/somewhere");
	}

	#[test]
	fn test_request_url() {
		let headers = [];
		let req = Request::new("GET", "/path?query=1", &headers, &[]);
		assert_eq!(req.url().next(), Some(Cow::Borrowed("path")));

		let req = Request::new("GET", "/path", &headers, &[]);
		assert_eq!(req.url().next(), Some(Cow::Borrowed("path")));

		let req = Request::new("GET", "/path%20space", &headers, &[]);
		assert_eq!(req.url().next(), Some(Cow::Borrowed("path space")));

		let req = Request::new("GET", "/path+plus", &headers, &[]);
		assert_eq!(req.url().next(), Some(Cow::Borrowed("path+plus")));

		let req = Request::new("GET", "/path/to/somewhere", &headers, &[]);
		let mut url = req.url();
		assert_eq!(url.next(), Some(Cow::Borrowed("path")));
		assert_eq!(url.next(), Some(Cow::Borrowed("to")));
		assert_eq!(url.next(), Some(Cow::Borrowed("somewhere")));

		let req = Request::new("GET", "path/to/somewhere", &headers, &[]);
		let mut url = req.url();
		assert_eq!(url.next(), Some(Cow::Borrowed("path")));
		assert_eq!(url.next(), Some(Cow::Borrowed("to")));
		assert_eq!(url.next(), Some(Cow::Borrowed("somewhere")));
	}

	#[test]
	fn test_response_constructors() {
		let r = Response::ok();
		assert_eq!(r.status, 200);

		let r = Response::not_found();
		assert_eq!(r.status, 404);

		let r = Response::bad_request();
		assert_eq!(r.status, 400);

		let r = Response::temporary_redirect("/foo");
		assert_eq!(r.status, 307);
		assert_eq!(r.headers[0].0, "Location");
		assert_eq!(r.headers[0].1, "/foo");
	}

	#[test]
	fn test_response_with_body() {
		let r = Response::ok().with_body("hello", Some("text/plain"));
		assert_eq!(r.status, 200);
		assert!(r.body.is_some());
		assert_eq!(
			r.headers
				.iter()
				.find(|&(n, _)| n == "Content-Type")
				.unwrap()
				.1,
			"text/plain"
		);

		// Test replacing content type
		let r = r.with_body("world", Some("application/json"));
		assert_eq!(
			r.headers
				.iter()
				.find(|&(n, _)| n == "Content-Type")
				.unwrap()
				.1,
			"application/json"
		);
		assert_eq!(
			r.headers
				.iter()
				.filter(|&(n, _)| n == "Content-Type")
				.count(),
			1
		);

		// Test removing content type
		let r = r.with_body("data", Body::DEFAULT_CONTENT_TYPE);
		assert!(!r.headers.iter().any(|(n, _)| n == "Content-Type"));
	}

	#[test]
	fn test_request_params_plus_decoding() {
		let headers = [];
		let req = Request::new("GET", "/?a=b+c&d=e%20f&g=%2B", &headers, &[]);
		let params = req.params();
		assert_eq!(params.find("a").next(), Some(Cow::Borrowed("b c")));
		assert_eq!(params.find("d").next(), Some(Cow::Owned("e f".to_string())));
		assert_eq!(params.find("g").next(), Some(Cow::Owned("+".to_string())));
	}
}
