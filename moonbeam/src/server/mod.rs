//! # Server Module
//!
//! This module provides the core server implementations and traits for Moonbeam.
//!
//! Moonbeam uses a single-threaded-first execution model, where all connections are driven
//! by a `LocalExecutor` on the main thread. This allows for simple state management
//! without the need for `Send`/`Sync` or `Arc`/`Mutex`.
//!
//! ## Public Surface
//!
//! This module is the canonical home for everything about running a server:
//!
//! - The [`Server`] trait, the primary interface for handling requests. It is typically
//!   implemented using the `#[server]` or `router!` macros. For ease of use without macros, there
//!   are also helpers ([`AsyncFnServer`] and [`StatelessAsyncFnServer`]) that allow you to define
//!   request handlers using simple async functions.
//! - The serving entry points: [`bind`] binds synchronously and returns a [`BoundServer`] that owns
//!   the listener and knows its actual local address (useful for port `0`); [`BoundServer`] exposes
//!   `serve*` and `serve*_with_startup` methods; [`ServerHandle`] is a cheap, cloneable,
//!   `Send + Sync` external control handle returned by [`BoundServer::handle`]; [`try_serve`] and
//!   the legacy [`serve`], `serve_tls`, `serve_multi`, and `serve_multi_tls` wrappers combine
//!   binding and serving.
//! - Supporting types: [`Shutdown`] is the shared cooperative shutdown token; `ThreadCount` (with
//!   `mt`) configures worker threads; `TlsConfig` (with `tls`) configures TLS.
//! - [`task`]: Task management and spawning via [`Spawner`], plus the testing harness. Tracked
//!   tasks spawned through a spawner drain on shutdown.
//!
//! Shutdown is cooperative and shared through [`Shutdown`]. Triggering shutdown through
//! [`ServerHandle::shutdown`], [`Shutdown::trigger`], or the first OS signal (with `signals`) stops
//! the accept loop, closes the listener, wakes [`Shutdown`] waiters, and then drains tracked tasks
//! spawned through a [`Spawner`]. Startup hooks (`BoundServer::serve*_with_startup`) receive `&Server`,
//! a [`Spawner`], and a clone of the [`Shutdown`] token; multi-threaded variants run the hook once
//! per worker thread with that worker's local instance and spawner.
//!
//! ### Legacy entry points
//!
//! The free functions [`serve`], `serve_tls`, `serve_multi`, and `serve_multi_tls` are thin
//! wrappers over [`bind`] and the matching [`BoundServer`] `serve*` method. They accept any
//! `impl std::net::ToSocketAddrs`, bind synchronously **before** constructing the runtime,
//! spawning worker threads, or calling the server factory, and still panic with
//! `"Failed to bind to socket"` if binding fails. Unlike [`BoundServer`]'s `serve*` methods and
//! [`try_serve`], accept errors are logged and not returned. Prefer [`bind`] or [`try_serve`] when
//! you need the bound address, programmatic shutdown, startup hooks, or fallible error handling.
//!
//! ### Feature gates
//!
//! Serving entry points follow their transport/worker requirements: `serve_tls`, `try_serve_tls`,
//! and `BoundServer::serve_tls*` require `tls`; `serve_multi`, `try_serve_multi`, and
//! `BoundServer::serve_multi*` require `mt`; `serve_multi_tls`, `try_serve_multi_tls`, and
//! `BoundServer::serve_multi_tls*` require `mt` + `tls`. The core API ([`bind`], [`BoundServer`],
//! [`ServerHandle`], [`Shutdown`], [`serve`], [`try_serve`], `BoundServer::serve`, and
//! `BoundServer::serve_with_startup`) is available in all feature combinations.

use crate::http::{Body, Request, Response, canonical_reason};
use crate::tracing::{self, Instrument};
use async_io::Timer;
use futures_lite::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, FutureExt};
use httparse::Header;
use httpdate::fmt_http_date;
use parsing::{HeaderError, get_important_headers, parse_http_request, scan_for_header_end};
#[cfg(feature = "catchpanic")]
use std::panic::AssertUnwindSafe;
#[cfg(feature = "tracing")]
use std::time::Instant;
use std::{
	borrow::Cow,
	io::{Error, ErrorKind, Read, Write},
	mem::MaybeUninit,
	pin::Pin,
	sync::OnceLock,
	time::{Duration, SystemTime},
};
use task::Spawner;

const BUFSIZE: usize = 16 * 1024;
#[cfg(feature = "tracing")]
static REQUEST_ID_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

#[cfg(feature = "compress")]
mod compress;
mod helpers;
mod lifecycle;
#[cfg(feature = "mt")]
mod mt;
mod parsing;
mod shutdown;
mod signals;
mod st;
pub mod task;
mod task_tracker;
#[cfg(feature = "tls")]
mod tls;

pub use helpers::{AsyncFnServer, LifetimeDummy, StatelessAsyncFnServer};
#[cfg(feature = "mt")]
#[cfg_attr(docsrs, doc(cfg(feature = "mt")))]
pub use lifecycle::serve_multi;
#[cfg(all(feature = "mt", feature = "tls"))]
#[cfg_attr(docsrs, doc(cfg(all(feature = "mt", feature = "tls"))))]
pub use lifecycle::serve_multi_tls;
#[cfg(feature = "tls")]
#[cfg_attr(docsrs, doc(cfg(feature = "tls")))]
pub use lifecycle::serve_tls;
#[cfg(feature = "mt")]
#[cfg_attr(docsrs, doc(cfg(feature = "mt")))]
pub use lifecycle::try_serve_multi;
#[cfg(all(feature = "mt", feature = "tls"))]
#[cfg_attr(docsrs, doc(cfg(all(feature = "mt", feature = "tls"))))]
pub use lifecycle::try_serve_multi_tls;
#[cfg(feature = "tls")]
#[cfg_attr(docsrs, doc(cfg(feature = "tls")))]
pub use lifecycle::try_serve_tls;
pub use lifecycle::{BoundServer, ServerHandle, bind, serve, try_serve};
#[cfg(feature = "mt")]
#[cfg_attr(docsrs, doc(cfg(feature = "mt")))]
pub use mt::ThreadCount;
pub use shutdown::Shutdown;
#[cfg(feature = "tls")]
#[cfg_attr(docsrs, doc(cfg(feature = "tls")))]
pub use tls::TlsConfig;

/// Returns the maximum allowed size for an HTTP request body in bytes.
///
/// This value is read from the `MOONBEAM_MAX_BODY_SIZE` environment variable, which is expected to
/// be in Kilobytes (KB). If the variable is not set or cannot be parsed as a `usize`, it defaults
/// to 1024 KB (1MB). The value is cached after the first read for performance.
fn max_body_size() -> usize {
	static SIZE: OnceLock<usize> = OnceLock::new();
	*SIZE.get_or_init(|| {
		std::env::var("MOONBEAM_MAX_BODY_SIZE")
			.ok()
			.and_then(|s| s.parse::<usize>().ok())
			.map(|kb| kb * 1024)
			.unwrap_or(1024 * 1024)
	})
}

/// Represents an HTTP server that can handle requests.
///
/// This trait is the core interface for defining request handlers in Moonbeam.
/// Implementations are typically generated automatically by the `#[server]` or `router!` macros.
///
/// A note on lifetimes: to allow spawned tasks to reference state and allow responses to reference
/// state and requests, this unfortunately requires adding lifetime annotations to the `route`
/// function (`<'exec: 'req, 'req>`). The `#[server]` and `router!` macros handle these lifetimes
/// automatically, but if not using the macros you will need to pay attention to lifetimes on
/// function signatures.
///
/// # Example
/// ```
/// use moonbeam::{Server, Request, Response, Spawner};
///
/// struct MyServer;
///
/// impl Server for MyServer {
///     async fn route<'exec: 'req, 'req>(
///         &'exec self,
///         _req: Request<'req, 'req>,
///         _spawner: Spawner<'exec>) -> Response<'req>
///     {
///         Response::ok()
///     }
/// }
/// ```
pub trait Server {
	/// Handles an incoming HTTP request and returns a future that resolves to a response.
	///
	/// The future and response can safely borrow any of the function inputs.
	fn route<'exec: 'req, 'req>(
		&'exec self,
		request: Request<'req, 'req>,
		spawner: Spawner<'exec>,
	) -> impl Future<Output = Response<'req>>;
}

macro_rules! socket_write {
	($e:expr) => {
		if let Err(_error) = $e.await {
			tracing::debug!(error = ?_error, "Failed to write response");
			return Err(());
		}
	};
}

/// Handles a single connection socket.
///
/// This function reads HTTP requests from the socket, routes them using the provided `router`,
/// and writes back the response. It handles:
/// - HTTP parsing
/// - Response compression (if enabled)
/// - Response writing
/// - Keep-alive connections
///
/// # Arguments
///
/// * `socket` - The connection socket (must implement `AsyncRead` and `AsyncWrite`).
/// * `router` - The server implementation to route requests to.
/// * `spawner` - The spawner to use for spawning background tasks.
async fn handle_socket<'server: 'exec, 'exec, R: Server, S>(
	mut socket: S,
	router: &'server R,
	spawner: Spawner<'exec>,
) where
	S: AsyncRead + AsyncWrite + Unpin + 'static,
{
	let mut buf = vec![0; BUFSIZE];
	let (reqbuf, respbuf) = buf.split_at_mut(BUFSIZE / 2);
	let mut total = 0;

	while total < reqbuf.len() {
		let mut start = match read_from_socket(&mut socket, &mut reqbuf[total..], total).await {
			Ok((start, end)) => {
				total = end;
				start.saturating_sub(3)
			}
			Err(r) => {
				if let Some(r) = r {
					write_error_response(&mut socket, r, respbuf).await;
				}
				return;
			}
		};

		while let Some(n) = scan_for_header_end(&reqbuf[start..total]) {
			let offset = start + n;
			tracing::trace!(offset, total, "HTTP header read");

			let (head, body) = reqbuf.split_at_mut(offset);

			let mut headers = [const { MaybeUninit::<Header>::uninit() }; 32];
			let req = match parse_http_request(head, &mut headers) {
				Err(_error) => {
					tracing::debug!(error = ?_error, "Failed to parse HTTP header");
					write_error_response(
						&mut socket,
						Response::bad_request().with_header("Connection", "close"),
						respbuf,
					)
					.await;
					return;
				}
				Ok(req) => req,
			};

			let (contentlength, close) = match get_important_headers(&req) {
				Ok(h) => (h.content_length, h.close),
				Err(error) => {
					write_header_error(&mut socket, error, respbuf).await;
					return;
				}
			};

			#[cfg(feature = "tracing")]
			let request_id = REQUEST_ID_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
			let result = process_request(
				req,
				&mut socket,
				router,
				spawner,
				respbuf,
				body,
				total - offset,
				contentlength,
				#[cfg(feature = "tracing")]
				Instant::now(),
			)
			.instrument(tracing::info_span!(
				"request",
				method = req.method,
				path = req.path,
				request_id,
				status = tracing::field::Empty,
			))
			.await;

			if result.is_err() {
				// All error paths in process_request log errors, so no need to do so here
				return;
			}

			if close {
				tracing::trace!(
					reason = "Got Connection: close header",
					"Closing connection"
				);
				return;
			}

			// Reset the request buffer
			let reqlen = offset + contentlength;
			if reqlen < total {
				reqbuf.copy_within(reqlen..total, 0);
				total -= reqlen;
			} else {
				total = 0;
			}
			start = 0;
		}
	}

	write_error_response(
		&mut socket,
		Response::headers_too_large().with_header("Connection", "close"),
		respbuf,
	)
	.await;
	tracing::debug!(
		error = "request headers too large",
		"Failed to read HTTP request"
	);
	tracing::trace!(reason = "Error", "Closing connection");
}

#[allow(clippy::too_many_arguments)]
async fn process_request<'buf, 'server: 'exec, 'exec, R: Server, S>(
	mut req: Request<'_, 'buf>,
	socket: &mut S,
	router: &'server R,
	spawner: Spawner<'exec>,
	respbuf: &mut [u8],
	body: &'buf mut [u8],
	valid_body_len: usize,
	contentlength: usize,
	#[cfg(feature = "tracing")] _start_time: Instant,
) -> Result<(), ()>
where
	S: AsyncRead + AsyncWrite + Unpin,
{
	tracing::trace!("Processing request");
	tracing::trace!(content_length = contentlength);

	let body = {
		if contentlength > max_body_size() {
			tracing::debug!(
				content_length = contentlength,
				max_size = max_body_size(),
				"Failed to read HTTP body: too big"
			);
			write_error_response(
				socket,
				Response::content_too_large().with_header("Connection", "close"),
				respbuf,
			)
			.await;
			return Err(());
		}

		if contentlength > body.len() {
			let mut new_body = vec![0; contentlength];
			new_body[..valid_body_len].copy_from_slice(&body[..valid_body_len]);
			if let Err(_error) =
				read_body_with_timeout(socket, &mut new_body[valid_body_len..], respbuf).await
			{
				tracing::debug!(error = ?_error, "Failed to read HTTP body");
				return Err(());
			}

			Cow::Owned(new_body)
		} else {
			if contentlength > valid_body_len
				&& let Err(_error) = read_body_with_timeout(
					socket,
					&mut body[valid_body_len..contentlength],
					respbuf,
				)
				.await
			{
				tracing::debug!(error = ?_error, "Failed to read HTTP body");
				return Err(());
			}

			Cow::Borrowed(&body[..contentlength])
		}
	};
	req.body = &body;

	let head_method = req.method.eq_ignore_ascii_case("head");
	#[cfg(not(feature = "catchpanic"))]
	let mut resp = router.route(req, spawner).await;
	#[cfg(feature = "catchpanic")]
	let mut resp = match AssertUnwindSafe(router.route(req, spawner))
		.catch_unwind()
		.await
	{
		Ok(resp) => resp,
		Err(_error) => {
			tracing::Span::current().record("status", 500);
			tracing::error!(error = ?_error, "Panic in response handler");
			write_error_response(socket, Response::internal_server_error(), respbuf).await;
			// We can process additional requests after this, so return Ok
			return Ok(());
		}
	};

	#[cfg(feature = "compress")]
	compress::apply_compression(&req, &mut resp);

	tracing::Span::current().record("status", resp.status);

	tracing::info!(
		response.content_type = resp
			.headers
			.iter()
			.find(|&(n, _)| n.eq_ignore_ascii_case("content-type"))
			.map(|(_, v)| v),
		response.body_len = resp.body.as_ref().and_then(|b| b.len()),
		latency_ms = _start_time.elapsed().as_millis() as u64,
		"Request processed"
	);

	let (head, mut rest) = match write_response(&resp, respbuf) {
		Ok(buf) => buf,
		Err(_error) => {
			tracing::debug!(error = ?_error, "Failed to write response");
			write_error_response(socket, Response::internal_server_error(), respbuf).await;
			// We can try to process additional requests after this, so return Ok
			return Ok(());
		}
	};

	if head_method {
		let _body = resp.body.take();
		tracing::trace!(removed_body = _body.is_some(), "Processing HEAD request");
	}

	match resp.body {
		None => {
			socket_write!(socket.write_all(head));
			tracing::trace!("Wrote headers only");
		}
		Some(Body::Immediate(body)) if body.len() < rest.len() => {
			let _ = rest.write_all(body.as_slice());
			let len = head.len() + body.len();
			socket_write!(socket.write_all(&respbuf[..len]));
			tracing::trace!("Wrote headers and body in one shot");
		}
		Some(Body::Immediate(body)) => {
			socket_write!(socket.write_all(head));
			socket_write!(socket.write_all(body.as_slice()));
			tracing::trace!(body_len = body.len(), "Wrote headers and body separately");
		}
		Some(Body::Stream { data, len }) => {
			socket_write!(write_stream_body(socket, data, len, head));
			tracing::trace!(len, "Streamed body");
		}
		Some(Body::AsyncStream { data, len }) => {
			socket_write!(write_async_stream_body(socket, data, len, head));
			tracing::trace!(len, "Async streamed body");
		}
	}

	Ok(())
}

async fn read_from_socket<S>(
	socket: &mut S,
	buf: &mut [u8],
	total: usize,
) -> Result<(usize, usize), Option<Response<'static>>>
where
	S: AsyncRead + Unpin,
{
	match socket
		.read(buf)
		.or(async {
			Timer::after(Duration::from_secs(30)).await;
			Err(Error::new(ErrorKind::TimedOut, "Timeout"))
		})
		.await
	{
		Ok(0) => {
			if total > 0 {
				tracing::warn!(unused_bytes = total, "Remote closed connection");
			} else {
				tracing::trace!("Remote closed connection");
			}
			Err(None)
		}
		Ok(n) => {
			tracing::trace!(n, total, "Successful socket read");
			Ok((total, total + n))
		}
		Err(error) => {
			if error.kind() == std::io::ErrorKind::TimedOut {
				tracing::trace!("Socket read timed out");
				Err(Some(
					Response::request_timeout().with_header("Connection", "close"),
				))
			} else {
				tracing::debug!(?error, "Error reading socket");
				Err(None)
			}
		}
	}
}

#[cold]
async fn write_header_error<S>(socket: &mut S, error: HeaderError, respbuf: &mut [u8])
where
	S: AsyncRead + AsyncWrite + Unpin,
{
	let response = match error {
		HeaderError::ConflictingContentLength | HeaderError::ConflictingTransferEncoding => {
			tracing::debug!(
				"Rejected request due to conflicting Content-Length / Transfer-Encoding"
			);
			Response::bad_request().with_header("Connection", "close")
		}
		HeaderError::UnsupportedTransferEncoding => {
			tracing::debug!("Rejected request with unsupported Transfer-Encoding");
			Response::new_with_code(411).with_header("Connection", "close")
		}
	};
	write_error_response(socket, response, respbuf).await;
}

async fn read_body_with_timeout<S>(
	socket: &mut S,
	buf: &mut [u8],
	respbuf: &mut [u8],
) -> std::io::Result<()>
where
	S: AsyncRead + AsyncWrite + Unpin,
{
	match socket
		.read_exact(buf)
		.or(async {
			Timer::after(Duration::from_secs(30)).await;
			Err(Error::new(ErrorKind::TimedOut, "Body read timed out"))
		})
		.await
	{
		Err(error) if error.kind() == ErrorKind::TimedOut => {
			write_error_response(
				socket,
				Response::request_timeout().with_header("Connection", "close"),
				respbuf,
			)
			.await;
			Err(error)
		}
		x => x,
	}
}

async fn write_all_with_timeout<S>(socket: &mut S, buf: &[u8]) -> std::io::Result<()>
where
	S: AsyncWrite + Unpin,
{
	socket
		.write_all(buf)
		.or(async {
			Timer::after(Duration::from_secs(30)).await;
			Err(Error::new(ErrorKind::TimedOut, "Socket write timed out"))
		})
		.await
}

fn write_sanitized<W: Write>(mut writer: W, s: &str) -> Result<(), Error> {
	let mut last = 0;
	let bytes = s.as_bytes();
	for (i, &b) in bytes.iter().enumerate() {
		if b == b'\r' || b == b'\n' {
			writer.write_all(&bytes[last..i])?;
			writer.write_all(b" ")?;
			last = i + 1;
		}
	}
	writer.write_all(&bytes[last..])
}

fn write_response<'buf>(
	response: &Response,
	buffer: &'buf mut [u8],
) -> Result<(&'buf [u8], &'buf mut [u8]), Error> {
	let mut writer = &mut buffer[..];

	write!(
		writer,
		"HTTP/1.1 {} {}\r\n",
		response.status,
		canonical_reason(response.status)
	)?;

	let nobody = matches!(response.status, 100..200 | 204 | 205 | 304);

	let mut server = false;
	let mut date = false;
	let mut content_type = nobody;
	let mut content_length = nobody;
	let mut nosniff = false;
	let mut referrer = false;

	for (name, value) in response.headers.iter() {
		if name.eq_ignore_ascii_case("server") {
			server = true;
		} else if name.eq_ignore_ascii_case("date") {
			date = true;
		} else if name.eq_ignore_ascii_case("content-type") {
			if nobody {
				continue;
			}
			content_type = true;
		} else if name.eq_ignore_ascii_case("content-length") {
			if nobody {
				continue;
			}
			content_length = true;
		} else if name.eq_ignore_ascii_case("x-content-type-options") {
			nosniff = true;
		} else if name.eq_ignore_ascii_case("referrer-policy") {
			referrer = true;
		}

		write_sanitized(&mut writer, name)?;
		writer.write_all(b": ")?;
		write_sanitized(&mut writer, value)?;
		writer.write_all(b"\r\n")?;
	}

	tracing::trace!(
		server = !server,
		date = !date,
		content_type = !content_type,
		content_length = !content_length,
		nosniff = !nosniff,
		referrer = !referrer,
		"Writing default response headers"
	);

	// Add default headers
	if !server {
		writer.write_all(
			concat!(
				"Server: ",
				env!("CARGO_PKG_NAME"),
				"/",
				env!("CARGO_PKG_VERSION"),
				"\r\n"
			)
			.as_bytes(),
		)?;
	}

	if !date {
		write!(writer, "Date: {}\r\n", fmt_http_date(SystemTime::now()))?;
	}

	if !nosniff {
		writer.write_all(b"X-Content-Type-Options: nosniff\r\n")?;
	}

	if !referrer {
		writer.write_all(b"Referrer-Policy: strict-origin-when-cross-origin\r\n")?;
	}

	if !content_type && response.body.is_some() {
		writer.write_all(b"Content-Type: application/octet-stream\r\n")?;
	}

	if !content_length {
		match response.body.as_ref() {
			Some(body) => match body.len() {
				Some(len) => write!(writer, "Content-Length: {}\r\n", len)?,
				None => write!(writer, "Transfer-Encoding: chunked\r\n")?,
			},
			None => write!(writer, "Content-Length: 0\r\n")?,
		}
	}

	writer.write_all(b"\r\n")?;

	let writerlen = writer.len();
	let (header, remaining) = buffer.split_at_mut(buffer.len() - writerlen);
	Ok((header, remaining))
}

async fn write_stream_body<S>(
	socket: &mut S,
	data: Box<dyn Read + Send + 'static>,
	len: Option<u64>,
	head: &[u8],
) -> std::io::Result<()>
where
	S: AsyncWrite + Unpin,
{
	struct Buffer {
		data: Vec<u8>,
		len: usize,
	}

	let headlen = head.len();
	let mut respbufcopy = vec![0; BUFSIZE];
	respbufcopy[0..headlen].copy_from_slice(head);

	let (send_full, recv_full) = flume::bounded(2);
	let (send_empty, recv_empty) = flume::bounded(2);
	send_empty
		.send(Buffer {
			data: respbufcopy,
			len: headlen,
		})
		.unwrap();
	send_empty
		.send(Buffer {
			data: vec![0; BUFSIZE],
			len: 0,
		})
		.unwrap();

	let _reader = if len.is_none() {
		// Chunked transfer encoding
		blocking::unblock(move || -> std::io::Result<()> {
			let mut data = data;
			while let Ok(mut buf) = recv_empty.recv() {
				let start = buf.len;

				if BUFSIZE - start < 16 {
					if send_full.send(buf).is_err() {
						break;
					}
					continue;
				}

				let data_start = start + 7;
				#[cfg(not(feature = "catchpanic"))]
				let n = data.read(&mut buf.data[data_start..BUFSIZE - 2])?;
				#[cfg(feature = "catchpanic")]
				let n = std::panic::catch_unwind(AssertUnwindSafe(|| {
					data.read(&mut buf.data[data_start..BUFSIZE - 2])
				}))
				.map_err(|_error| {
					tracing::error!(error = ?_error, "Panic while streaming response");
					std::io::Error::other("Panic while streaming response")
				})??;

				if n == 0 {
					let term = b"0\r\n\r\n";
					buf.data[start..start + 5].copy_from_slice(term);
					buf.len += 5;
					let _ = send_full.send(buf);
					break;
				}

				let mut slice = &mut buf.data[start..data_start];
				write!(slice, "{:0>5x}\r\n", n).unwrap();

				buf.data[data_start + n] = b'\r';
				buf.data[data_start + n + 1] = b'\n';

				buf.len += 9 + n;

				if send_full.send(buf).is_err() {
					break;
				}
			}
			Ok(())
		})
	} else {
		// Known length
		blocking::unblock(move || -> std::io::Result<()> {
			let mut data = data;
			while let Ok(mut buf) = recv_empty.recv() {
				let slice = if buf.len > 0 {
					&mut buf.data[buf.len..]
				} else {
					&mut buf.data
				};
				#[cfg(not(feature = "catchpanic"))]
				let n = data.read(slice)?;
				#[cfg(feature = "catchpanic")]
				let n = std::panic::catch_unwind(AssertUnwindSafe(|| data.read(slice))).map_err(
					|_error| {
						tracing::error!(error = ?_error, "Panic while streaming response");
						std::io::Error::other("Panic while streaming response")
					},
				)??;

				if n == 0 {
					break;
				}

				buf.len += n;

				if send_full.send(buf).is_err() {
					break;
				}
			}
			Ok(())
		})
	};

	// Write filled buffers to the socket
	while let Ok(mut buf) = recv_full.recv_async().await {
		write_all_with_timeout(socket, &buf.data[0..buf.len]).await?;
		buf.len = 0;
		let _ = send_empty.send_async(buf).await;
	}

	// If reader failed, propogate that error
	_reader.await
}

async fn write_async_stream_body<'a, S>(
	socket: &mut S,
	mut data: Pin<Box<dyn AsyncRead + 'a>>,
	len: Option<u64>,
	head: &[u8],
) -> std::io::Result<()>
where
	S: AsyncWrite + Unpin,
{
	write_all_with_timeout(socket, head).await?;
	let mut buf = vec![0; BUFSIZE];

	if len.is_none() {
		// Chunked transfer encoding
		loop {
			#[cfg(not(feature = "catchpanic"))]
			let n = data.read(&mut buf[7..BUFSIZE - 2]).await?;
			#[cfg(feature = "catchpanic")]
			let n = AssertUnwindSafe(data.read(&mut buf[7..BUFSIZE - 2]))
				.catch_unwind()
				.await
				.map_err(|_error| {
					tracing::error!(error = ?_error, "Panic while streaming response");
					std::io::Error::other("Panic while streaming response")
				})??;
			if n == 0 {
				write_all_with_timeout(socket, b"0\r\n\r\n").await?;
				break;
			}

			let mut slice = &mut buf[0..7];
			write!(slice, "{:0>5x}\r\n", n).unwrap();

			buf[7 + n] = b'\r';
			buf[7 + n + 1] = b'\n';

			write_all_with_timeout(socket, &buf[0..7 + n + 2]).await?;
		}
	} else {
		// Known length
		loop {
			#[cfg(not(feature = "catchpanic"))]
			let n = data.read(&mut buf).await?;
			#[cfg(feature = "catchpanic")]
			let n = AssertUnwindSafe(data.read(&mut buf))
				.catch_unwind()
				.await
				.map_err(|_error| {
					tracing::error!(error = ?_error, "Panic while streaming response");
					std::io::Error::other("Panic while streaming response")
				})??;
			if n == 0 {
				break;
			}
			write_all_with_timeout(socket, &buf[..n]).await?;
		}
	}

	Ok(())
}

async fn write_error_response<S>(socket: &mut S, response: Response<'_>, buffer: &mut [u8])
where
	S: AsyncWrite + Unpin,
{
	let (head, _) = match write_response(&response, buffer) {
		Ok(buf) => buf,
		Err(_error) => {
			tracing::debug!(error = ?_error, "Failed to write response");
			return;
		}
	};

	if let Err(_error) = socket.write_all(head).await {
		tracing::debug!(error = ?_error, "Failed to write response");
	}
}

#[cfg(test)]
mod tests {
	use super::task::Executor;
	use super::*;
	use futures_lite::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
	use piper::{Reader, Writer};
	use std::pin::{Pin, pin};
	use std::task::{Context, Poll};

	#[test]
	fn test_write_response() {
		let response = Response::new_with_code(201)
			.with_header("X-Custom", "test")
			.with_body("test body", Body::DEFAULT_CONTENT_TYPE);

		let mut buffer = vec![0u8; 256];
		let result = write_response(&response, &mut buffer).unwrap();

		let response_str = std::str::from_utf8(result.0).unwrap();

		// Should contain status line
		assert!(response_str.contains("HTTP/1.1 201"));

		// Should contain custom header
		assert!(response_str.contains("X-Custom: test"));

		// Should contain default headers
		assert!(response_str.contains("Server: moonbeam/0.10"));
		assert!(response_str.contains("Content-Type: application/octet-stream"));
		assert!(response_str.contains("Content-Length: 9"));
		assert!(response_str.contains("Date:"));

		// Should end with \r\n\r\n
		assert!(response_str.ends_with("\r\n\r\n"));
	}

	#[test]
	fn test_write_response_custom_headers_override_defaults() {
		let response = Response::ok()
			.with_header("Server", "custom-server")
			.with_header("Content-Type", "text/plain");

		let mut buffer = vec![0u8; 256];
		let result = write_response(&response, &mut buffer).unwrap();

		let response_str = std::str::from_utf8(result.0).unwrap();

		// Should use custom headers instead of defaults
		assert!(response_str.contains("Server: custom-server"));
		assert!(response_str.contains("Content-Type: text/plain"));

		// Should not contain default server header
		assert!(!response_str.contains("Server: moonbeam/0.1"));
		assert!(!response_str.contains("Content-Type: application/octet-stream"));
	}

	#[test]
	fn test_write_response_all_default_headers_set() {
		let response = Response::ok()
			.with_body("hello", Body::DEFAULT_CONTENT_TYPE)
			.with_header("Server", "custom-server")
			.with_header("Date", "Wed, 21 Oct 2015 07:28:00 GMT")
			.with_header("Content-Type", "text/plain")
			.with_header("Content-Length", "5");

		let mut buffer = vec![0u8; 512];
		let result = write_response(&response, &mut buffer).unwrap();
		let response_str = std::str::from_utf8(result.0).unwrap();

		// Should only contain custom headers, no duplicate defaults
		assert!(response_str.contains("Server: custom-server"));
		assert!(response_str.contains("Date: Wed, 21 Oct 2015 07:28:00 GMT"));
		assert!(response_str.contains("Content-Type: text/plain"));
		assert!(response_str.contains("Content-Length: 5"));

		// Count occurrences to ensure no duplicates
		assert_eq!(response_str.matches("Server:").count(), 1);
		assert_eq!(response_str.matches("Date:").count(), 1);
		assert_eq!(response_str.matches("Content-Type:").count(), 1);
		assert_eq!(response_str.matches("Content-Length:").count(), 1);
	}

	#[test]
	fn test_write_response_empty_body() {
		let response = Response::empty();

		let mut buffer = vec![0u8; 256];
		let result = write_response(&response, &mut buffer).unwrap();

		let response_str = std::str::from_utf8(result.0).unwrap();

		assert!(response_str.contains("HTTP/1.1 204"));
		assert!(!response_str.contains("Content-Length:"));
	}

	struct MockStream {
		reader: Reader,
		writer: Writer,
	}

	impl AsyncRead for MockStream {
		fn poll_read(
			mut self: Pin<&mut Self>,
			cx: &mut Context<'_>,
			buf: &mut [u8],
		) -> Poll<std::io::Result<usize>> {
			Pin::new(&mut self.reader).poll_read(cx, buf)
		}
	}

	impl AsyncWrite for MockStream {
		fn poll_write(
			mut self: Pin<&mut Self>,
			cx: &mut Context<'_>,
			buf: &[u8],
		) -> Poll<std::io::Result<usize>> {
			Pin::new(&mut self.writer).poll_write(cx, buf)
		}

		fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
			Pin::new(&mut self.writer).poll_flush(cx)
		}

		fn poll_close(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
			Pin::new(&mut self.writer).poll_close(cx)
		}
	}

	struct MockServer;
	impl Server for MockServer {
		async fn route<'e: 'r, 'r>(
			&'e self,
			req: Request<'r, '_>,
			_spawner: Spawner<'e>,
		) -> Response<'r> {
			if req.path == "/error" {
				panic!("forced panic");
			} else if req.path == "/error/stream" {
				Response::new_from_sse_fn(async |_| panic!("forced panic"))
			} else {
				Response::ok().with_body(format!("Hello {}", req.path), Body::DEFAULT_CONTENT_TYPE)
			}
		}
	}

	#[test]
	fn test_handle_socket_simple_request() {
		let (reader, mut client_tx) = piper::pipe(1024);
		let (mut client_rx, writer) = piper::pipe(1024);
		let socket = MockStream { reader, writer };

		let server = MockServer;
		let executor = pin!(Executor::new());

		let handle_future = handle_socket(socket, &server, unsafe { executor.as_ref().spawner() });

		let test_future = async move {
			client_tx
				.write_all(b"GET /world HTTP/1.1\r\n\r\n")
				.await
				.unwrap();

			let mut buf = vec![0u8; 1024];
			let n = client_rx.read(&mut buf).await.unwrap();
			let response = std::str::from_utf8(&buf[..n]).unwrap();

			assert!(response.contains("HTTP/1.1 200 OK"));
			assert!(response.contains("Hello /world"));
		};

		futures_lite::future::block_on(async {
			futures_lite::future::zip(handle_future, test_future).await;
		});
	}

	#[test]
	fn test_handle_socket_keep_alive() {
		let (reader, mut client_tx) = piper::pipe(1024);
		let (mut client_rx, writer) = piper::pipe(1024);
		let socket = MockStream { reader, writer };

		let server = MockServer;
		let executor = pin!(Executor::new());

		let handle_future = handle_socket(socket, &server, unsafe { executor.as_ref().spawner() });

		let test_future = async move {
			client_tx
				.write_all(b"GET /one HTTP/1.1\r\n\r\n")
				.await
				.unwrap();

			let mut buf = [0u8; 1024];
			let n = client_rx.read(&mut buf).await.unwrap();
			let response = std::str::from_utf8(&buf[..n]).unwrap();
			assert!(response.contains("Hello /one"));

			client_tx
				.write_all(b"GET /two HTTP/1.1\r\n\r\n")
				.await
				.unwrap();

			let n = client_rx.read(&mut buf).await.unwrap();
			let response = std::str::from_utf8(&buf[..n]).unwrap();
			assert!(response.contains("Hello /two"));
		};

		futures_lite::future::block_on(async {
			futures_lite::future::zip(handle_future, test_future).await;
		});
	}

	#[test]
	fn test_handle_socket_malformed() {
		let (reader, mut client_tx) = piper::pipe(1024);
		let (mut client_rx, writer) = piper::pipe(1024);
		let socket = MockStream { reader, writer };
		let server = MockServer;
		let executor = pin!(Executor::new());

		let handle_future = handle_socket(socket, &server, unsafe { executor.as_ref().spawner() });

		let test_future = async move {
			client_tx.write_all(b"GARBAGE\r\n\r\n").await.unwrap();

			let mut buf = [0u8; 1024];
			let n = client_rx.read(&mut buf).await.unwrap();
			let response = std::str::from_utf8(&buf[..n]).unwrap();

			assert!(response.contains("400 Bad Request"));
		};

		futures_lite::future::block_on(async {
			futures_lite::future::zip(handle_future, test_future).await;
		});
	}

	#[test]
	#[cfg(feature = "catchpanic")]
	fn test_handle_socket_route_panic() {
		let (reader, mut client_tx) = piper::pipe(1024);
		let (mut client_rx, writer) = piper::pipe(1024);
		let socket = MockStream { reader, writer };
		let server = MockServer;
		let executor = pin!(Executor::new());

		let handle_future = handle_socket(socket, &server, unsafe { executor.as_ref().spawner() });

		let test_future = async move {
			client_tx
				.write_all(b"GET /error HTTP/1.1\r\n\r\n")
				.await
				.unwrap();

			let mut buf = [0u8; 1024];
			let n = client_rx.read(&mut buf).await.unwrap();
			let response = std::str::from_utf8(&buf[..n]).unwrap();

			assert!(response.contains("500 Internal Server Error"));
		};

		futures_lite::future::block_on(async {
			futures_lite::future::zip(handle_future, test_future).await;
		});
	}

	#[test]
	#[cfg(feature = "catchpanic")]
	fn test_handle_socket_stream_panic() {
		let (reader, mut client_tx) = piper::pipe(1024);
		let (mut client_rx, writer) = piper::pipe(1024);
		let socket = MockStream { reader, writer };
		let server = MockServer;
		let executor = pin!(Executor::new());

		let handle_future = handle_socket(socket, &server, unsafe { executor.as_ref().spawner() });

		let test_future = async move {
			client_tx
				.write_all(b"GET /error/stream HTTP/1.1\r\n\r\n")
				.await
				.unwrap();

			let mut buf = [0u8; 1024];
			let n = client_rx.read(&mut buf).await.unwrap();
			let response = std::str::from_utf8(&buf[..n]).unwrap();

			assert!(response.contains("HTTP/1.1 200 OK"));
			assert!(!response.contains("Hello"));
		};

		futures_lite::future::block_on(async {
			futures_lite::future::zip(handle_future, test_future).await;
		});
	}

	struct StreamServer;
	impl Server for StreamServer {
		async fn route<'e: 'r, 'r>(
			&'e self,
			req: Request<'r, '_>,
			_spawner: Spawner<'e>,
		) -> Response<'r> {
			if req.path == "/stream" {
				let content = "Streamed Content";
				let body = Body::Stream {
					len: Some(content.len() as u64),
					data: Box::new(std::io::Cursor::new(content)),
				};
				Response::ok().with_body(body, Body::DEFAULT_CONTENT_TYPE)
			} else if req.path == "/chunked" {
				let content = "Chunked Content";
				let body = Body::Stream {
					data: Box::new(std::io::Cursor::new(content)),
					len: None,
				};
				Response::ok().with_body(body, Body::DEFAULT_CONTENT_TYPE)
			} else {
				Response::not_found()
			}
		}
	}

	#[test]
	fn test_handle_socket_stream_body_known_length() {
		let (reader, mut client_tx) = piper::pipe(1024);
		let (mut client_rx, writer) = piper::pipe(1024);
		let socket = MockStream { reader, writer };

		let server = StreamServer;
		let executor = pin!(Executor::new());

		let handle_future = handle_socket(socket, &server, unsafe { executor.as_ref().spawner() });

		let test_future = async move {
			client_tx
				.write_all(b"GET /stream HTTP/1.1\r\n\r\n")
				.await
				.unwrap();

			let mut buf = vec![0u8; 1024];
			let mut total_read = 0;
			loop {
				let n = client_rx.read(&mut buf[total_read..]).await.unwrap();
				if n == 0 {
					break;
				}
				total_read += n;
				if total_read >= buf.len() {
					break;
				}
				// Simple heuristic to stop reading if we got body
				if std::str::from_utf8(&buf[..total_read])
					.unwrap()
					.contains("Streamed Content")
				{
					break;
				}
			}
			let response = std::str::from_utf8(&buf[..total_read]).unwrap();

			assert!(response.contains("HTTP/1.1 200 OK"));
			assert!(response.contains("Content-Length: 16"));
			assert!(response.contains("Streamed Content"));
		};

		futures_lite::future::block_on(async {
			futures_lite::future::zip(handle_future, test_future).await;
		});
	}

	#[test]
	fn test_handle_socket_stream_body_chunked() {
		let (reader, mut client_tx) = piper::pipe(1024);
		let (mut client_rx, writer) = piper::pipe(1024);
		let socket = MockStream { reader, writer };

		let server = StreamServer;
		let executor = pin!(Executor::new());

		let handle_future = handle_socket(socket, &server, unsafe { executor.as_ref().spawner() });

		let test_future = async move {
			client_tx
				.write_all(b"GET /chunked HTTP/1.1\r\nConnection: close\r\n\r\n")
				.await
				.unwrap();

			let mut buf = vec![0u8; 1024];
			let mut total_read = 0;
			loop {
				let n = client_rx.read(&mut buf[total_read..]).await.unwrap();
				if n == 0 {
					break;
				}
				total_read += n;
				if total_read >= buf.len() {
					break;
				}
				if std::str::from_utf8(&buf[..total_read])
					.unwrap()
					.ends_with("0\r\n\r\n")
				{
					break;
				}
			}
			let response = std::str::from_utf8(&buf[..total_read]).unwrap();
			println!("{}", response);

			assert!(response.contains("HTTP/1.1 200 OK"));
			assert!(response.contains("Transfer-Encoding: chunked"));
			assert!(response.ends_with("f\r\nChunked Content\r\n0\r\n\r\n"));
		};

		futures_lite::future::block_on(async {
			futures_lite::future::zip(handle_future, test_future).await;
		});
	}

	struct AsyncStreamServer;
	impl Server for AsyncStreamServer {
		async fn route<'e: 'r, 'r>(
			&'e self,
			req: Request<'r, '_>,
			_spawner: Spawner<'e>,
		) -> Response<'r> {
			if req.path == "/async-stream" {
				// Known length: use from_async_read with a known-length AsyncRead
				let content = b"async body".to_vec();
				let len = content.len() as u64;
				let body = Body::from_async_read(futures_lite::io::Cursor::new(content), Some(len));
				Response::ok().with_body(body, Body::DEFAULT_CONTENT_TYPE)
			} else if req.path == "/async-chunked" {
				// No length → chunked transfer encoding
				let body = Body::from_stream_fn(async |writer| {
					writer.write(b"chunked ").await;
					writer.write(b"async").await;
				});
				Response::ok().with_body(body, Body::DEFAULT_CONTENT_TYPE)
			} else {
				Response::not_found()
			}
		}
	}

	#[test]
	fn test_handle_socket_async_stream_body_known_length() {
		let (reader, mut client_tx) = piper::pipe(1024);
		let (mut client_rx, writer) = piper::pipe(1024);
		let socket = MockStream { reader, writer };

		let server = AsyncStreamServer;
		let executor = pin!(Executor::new());

		let handle_future = handle_socket(socket, &server, unsafe { executor.as_ref().spawner() });

		let test_future = async move {
			client_tx
				.write_all(b"GET /async-stream HTTP/1.1\r\nConnection: close\r\n\r\n")
				.await
				.unwrap();

			let mut buf = vec![0u8; 1024];
			let mut total_read = 0;
			loop {
				let n = client_rx.read(&mut buf[total_read..]).await.unwrap();
				if n == 0 {
					break;
				}
				total_read += n;
				if std::str::from_utf8(&buf[..total_read])
					.unwrap()
					.contains("async body")
				{
					break;
				}
			}
			let response = std::str::from_utf8(&buf[..total_read]).unwrap();

			assert!(response.contains("HTTP/1.1 200 OK"));
			assert!(response.contains("Content-Length: 10"));
			assert!(response.ends_with("async body"));
		};

		futures_lite::future::block_on(async {
			futures_lite::future::zip(handle_future, test_future).await;
		});
	}

	#[test]
	fn test_handle_socket_async_stream_body_chunked() {
		let (reader, mut client_tx) = piper::pipe(1024);
		let (mut client_rx, writer) = piper::pipe(1024);
		let socket = MockStream { reader, writer };

		let server = AsyncStreamServer;
		let executor = pin!(Executor::new());

		let handle_future = handle_socket(socket, &server, unsafe { executor.as_ref().spawner() });

		let test_future = async move {
			client_tx
				.write_all(b"GET /async-chunked HTTP/1.1\r\nConnection: close\r\n\r\n")
				.await
				.unwrap();

			let mut buf = vec![0u8; 1024];
			let mut total_read = 0;
			loop {
				let n = client_rx.read(&mut buf[total_read..]).await.unwrap();
				if n == 0 {
					break;
				}
				total_read += n;
				if std::str::from_utf8(&buf[..total_read])
					.unwrap_or_default()
					.ends_with("0\r\n\r\n")
				{
					break;
				}
			}
			let response = std::str::from_utf8(&buf[..total_read]).unwrap();

			assert!(response.contains("HTTP/1.1 200 OK"));
			assert!(response.contains("Transfer-Encoding: chunked"));
			// "chunked async" = 13 bytes = 0x0d
			assert!(response.ends_with("0000d\r\nchunked async\r\n0\r\n\r\n"));
		};

		futures_lite::future::block_on(async {
			futures_lite::future::zip(handle_future, test_future).await;
		});
	}

	#[test]
	fn test_handle_socket_head_with_async_stream_body() {
		let (reader, mut client_tx) = piper::pipe(1024);
		let (mut client_rx, writer) = piper::pipe(1024);
		let socket = MockStream { reader, writer };

		let server = AsyncStreamServer;
		let executor = pin!(Executor::new());

		let handle_future = handle_socket(socket, &server, unsafe { executor.as_ref().spawner() });

		let test_future = async move {
			client_tx
				.write_all(b"HEAD /async-stream HTTP/1.1\r\nConnection: close\r\n\r\n")
				.await
				.unwrap();

			let mut buf = vec![0u8; 1024];
			let mut total_read = 0;
			loop {
				let n = client_rx.read(&mut buf[total_read..]).await.unwrap();
				if n == 0 {
					break;
				}
				total_read += n;
				// HEAD response headers end with \r\n\r\n and no body follows
				if std::str::from_utf8(&buf[..total_read])
					.unwrap_or_default()
					.contains("\r\n\r\n")
				{
					break;
				}
			}
			let response = std::str::from_utf8(&buf[..total_read]).unwrap();

			assert!(response.contains("HTTP/1.1 200 OK"));
			assert!(response.contains("Content-Length: 10"));
			// HEAD must not include a body
			assert!(!response.contains("async body"));
		};

		futures_lite::future::block_on(async {
			futures_lite::future::zip(handle_future, test_future).await;
		});
	}

	#[test]
	fn test_write_response_sanitization() {
		let response = Response::ok()
			.with_header("X-Injected\r\nHeader", "value")
			.with_header("X-Value", "contains\r\nnewline");

		let mut buffer = vec![0u8; 1024];
		let (head, _) = write_response(&response, &mut buffer).unwrap();
		let head_str = std::str::from_utf8(head).unwrap();

		// Check sanitization
		assert!(head_str.contains("X-Injected  Header: value"));
		assert!(head_str.contains("X-Value: contains  newline"));

		// Check default security headers
		assert!(head_str.contains("X-Content-Type-Options: nosniff"));
		assert!(head_str.contains("Referrer-Policy: strict-origin-when-cross-origin"));
	}

	#[test]
	fn test_header_stripping_304() {
		// Response with content headers but 304 status
		let response = Response::not_modified(Some("text/html"))
			.with_header("Content-Length", "100")
			.with_header("ETag", "\"123\"");

		let mut buffer = vec![0u8; 1024];
		let (head, _) = write_response(&response, &mut buffer).unwrap();
		let head_str = std::str::from_utf8(head).unwrap();

		assert!(head_str.contains("HTTP/1.1 304 Not Modified"));
		assert!(head_str.contains("ETag: \"123\""));
		assert!(!head_str.contains("Content-Type:"));
		assert!(!head_str.contains("Content-Length:"));
	}

	#[test]
	fn test_header_stripping_204() {
		// Response with content headers but 204 status
		let response = Response::empty()
			.with_header("Content-Type", "application/json")
			.with_header("Content-Length", "50");

		let mut buffer = vec![0u8; 1024];
		let (head, _) = write_response(&response, &mut buffer).unwrap();
		let head_str = std::str::from_utf8(head).unwrap();

		assert!(head_str.contains("HTTP/1.1 204 No Content"));
		assert!(!head_str.contains("Content-Type:"));
		assert!(!head_str.contains("Content-Length:"));
	}

	struct EchoServer;
	impl Server for EchoServer {
		async fn route<'e: 'r, 'r>(
			&'e self,
			req: Request<'r, '_>,
			_spawner: Spawner<'e>,
		) -> Response<'r> {
			// Return body length as string
			let len = req.body.len();
			Response::ok().with_body(format!("{}", len), Body::DEFAULT_CONTENT_TYPE)
		}
	}

	#[test]
	fn test_handle_socket_large_body() {
		let (reader, mut client_tx) = piper::pipe(65536);
		let (mut client_rx, writer) = piper::pipe(1024);
		let socket = MockStream { reader, writer };

		let server = EchoServer;
		let executor = pin!(Executor::new());

		let handle_future = handle_socket(socket, &server, unsafe { executor.as_ref().spawner() });

		let body_size = 20 * 1024; // 20KB
		let body_content = vec![b'a'; body_size];

		let test_future = async move {
			let request_head = format!(
				"POST /echo HTTP/1.1\r\nContent-Length: {}\r\n\r\n",
				body_size
			);
			client_tx.write_all(request_head.as_bytes()).await.unwrap();
			client_tx.write_all(&body_content).await.unwrap();

			let mut buf = vec![0u8; 1024];
			let n = client_rx.read(&mut buf).await.unwrap();
			let response = std::str::from_utf8(&buf[..n]).unwrap();

			assert!(response.contains("HTTP/1.1 200 OK"));
			// EchoServer returns body length
			assert!(response.ends_with(&format!("\r\n\r\n{}", body_size)));
		};

		futures_lite::future::block_on(async {
			futures_lite::future::zip(handle_future, test_future).await;
		});
	}

	#[test]
	fn test_handle_socket_too_large_body() {
		let (reader, mut client_tx) = piper::pipe(65536);
		let (mut client_rx, writer) = piper::pipe(1024);
		let socket = MockStream { reader, writer };

		let server = EchoServer;
		let executor = pin!(Executor::new());

		let handle_future = handle_socket(socket, &server, unsafe { executor.as_ref().spawner() });

		let body_size = 1024 * 1024 + 10; // 1MB + 10 bytes

		let test_future = async move {
			let request_head = format!(
				"POST /echo HTTP/1.1\r\nContent-Length: {}\r\n\r\n",
				body_size
			);
			client_tx.write_all(request_head.as_bytes()).await.unwrap();
			// We don't need to write the full body to trigger the check,
			// the server checks Content-Length header first.

			let mut buf = vec![0u8; 1024];
			let n = client_rx.read(&mut buf).await.unwrap();
			let response = std::str::from_utf8(&buf[..n]).unwrap();

			assert!(response.contains("HTTP/1.1 413 Content Too Large"));
		};

		futures_lite::future::block_on(async {
			futures_lite::future::zip(handle_future, test_future).await;
		});
	}

	#[test]
	fn test_handle_socket_smuggling_rejection() {
		let (reader, mut client_tx) = piper::pipe(1024);
		let (mut client_rx, writer) = piper::pipe(1024);
		let socket = MockStream { reader, writer };

		let server = EchoServer;
		let executor = pin!(Executor::new());

		let handle_future = handle_socket(socket, &server, unsafe { executor.as_ref().spawner() });

		let test_future = async move {
			// Send conflicting TE and CL
			let req = "POST /echo HTTP/1.1\r\nHost: example.com\r\nTransfer-Encoding: \
				chunked\r\nContent-Length: 10\r\n\r\n";
			client_tx.write_all(req.as_bytes()).await.unwrap();

			let mut buf = vec![0u8; 1024];
			let n = client_rx.read(&mut buf).await.unwrap();
			let response = std::str::from_utf8(&buf[..n]).unwrap();

			assert!(response.contains("HTTP/1.1 400 Bad Request"));
		};

		futures_lite::future::block_on(async {
			futures_lite::future::zip(handle_future, test_future).await;
		});
	}
}
