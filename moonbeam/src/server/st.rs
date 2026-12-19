//! # Single-Threaded Server
//!
//! This module implements the single-threaded server runtime for Moonbeam.
//!
//! The `serve` function provides a convenient way to run a Moonbeam server using a `LocalExecutor`
//! on the main thread. This allows handlers to access non-`Send`/`Sync` state safely.
//!
//! ## Execution Model
//!
//! - Incoming connections are accepted in a loop.
//! - Each connection is handled by a new local task spawned on the `LocalExecutor`.
//! - All tasks run on the same thread, meaning no true parallelism between handlers.
//! - I/O is asynchronous, so multiple connections can be handled concurrently.
//! - If a handler performs blocking I/O or heavy CPU work, it will block all other connections.

use super::shutdown::Shutdown;
use super::signals::SignalSource;
use super::task::{DRAIN_TIMEOUT, Executor, Spawner};
use super::{Server, handle_socket};
use crate::tracing::{self, Instrument};
use async_net::TcpListener;
use futures_lite::FutureExt;
#[cfg(feature = "tls")]
use rustls::ServerConfig;
use std::io;
use std::pin::pin;

/// Runs a single-threaded server on an already-bound listener.
pub(super) fn serve_bound<F, T, S>(
	listener: TcpListener,
	shutdown: Shutdown,
	factory: F,
	startup: S,
) -> io::Result<()>
where
	F: FnOnce() -> T,
	T: Server,
	S: for<'exec> FnOnce(&'exec T, Spawner<'exec>, Shutdown),
{
	let server = factory();
	let executor = pin!(Executor::new());
	// SAFETY: Spawner does not outlive this function, since accept_loop ensures the 'exec lifetime
	// is shorter than server, which is local.
	let spawner = unsafe { executor.as_ref().spawner() };
	async_io::block_on(executor.run(async {
		startup(&server, spawner, shutdown.clone());
		let signals = SignalSource::new();
		let signal_shutdown = shutdown.clone();

		let lifecycle = async {
			let result = accept_loop(listener, &server, spawner, &shutdown).await;
			// Idempotent; also covers the accept-error path.
			shutdown.trigger();
			spawner
				.drain(DRAIN_TIMEOUT, shutdown.wait_forced())
				.await
				.log();
			result
		};

		let signal = async {
			signals.drive(signal_shutdown).await;
			Ok(())
		};

		lifecycle.or(signal).await
	}))
}

async fn accept_loop<'server: 'exec, 'exec, S: Server>(
	listener: TcpListener,
	server: &'server S,
	spawner: Spawner<'exec>,
	shutdown: &Shutdown,
) -> io::Result<()> {
	loop {
		match shutdown.run_until_shutdown(listener.accept()).await {
			Some(Ok((socket, _addr))) => {
				let _ = socket.set_nodelay(true);
				spawner.spawn(
					handle_socket(socket, server, spawner)
						.instrument(tracing::info_span!("conn", remote = %_addr)),
				);
			}
			Some(Err(error)) => {
				tracing::error!(?error, "Failed to accept connection, shutting down");
				return Err(error);
			}
			None => {
				tracing::debug!("Shutdown requested");
				return Ok(());
			}
		}
	}
}

#[cfg(feature = "tls")]
pub(super) fn serve_bound_tls<F, T, S>(
	listener: TcpListener,
	tls_config: ServerConfig,
	shutdown: Shutdown,
	factory: F,
	startup: S,
) -> io::Result<()>
where
	F: FnOnce() -> T,
	T: Server,
	S: for<'exec> FnOnce(&'exec T, Spawner<'exec>, Shutdown),
{
	let server = factory();
	let executor = pin!(Executor::new());
	// SAFETY: Spawner does not outlive this function, since accept_loop_tls ensures the 'exec
	// lifetime is shorter than server, which is local.
	let spawner = unsafe { executor.as_ref().spawner() };
	async_io::block_on(executor.run(async {
		startup(&server, spawner, shutdown.clone());
		let signals = SignalSource::new();
		let signal_shutdown = shutdown.clone();

		let lifecycle = async {
			let result = accept_loop_tls(listener, tls_config, &server, spawner, &shutdown).await;
			// Idempotent; also covers the accept-error path.
			shutdown.trigger();
			spawner
				.drain(DRAIN_TIMEOUT, shutdown.wait_forced())
				.await
				.log();
			result
		};

		let signal = async {
			signals.drive(signal_shutdown).await;
			Ok(())
		};

		lifecycle.or(signal).await
	}))
}

#[cfg(feature = "tls")]
async fn accept_loop_tls<'server: 'exec, 'exec, S: Server>(
	listener: TcpListener,
	tls_config: ServerConfig,
	server: &'server S,
	spawner: Spawner<'exec>,
	shutdown: &Shutdown,
) -> io::Result<()> {
	use futures_rustls::TlsAcceptor;
	use std::sync::Arc;

	let acceptor = TlsAcceptor::from(Arc::new(tls_config));

	loop {
		match shutdown.run_until_shutdown(listener.accept()).await {
			Some(Ok((socket, _addr))) => {
				let _ = socket.set_nodelay(true);
				let acceptor = acceptor.clone();
				spawner.spawn(async move {
					match acceptor.accept(socket).await {
						Ok(tls_stream) => {
							handle_socket(tls_stream, server, spawner)
								.instrument(tracing::info_span!("conn", remote = %_addr))
								.await;
						}
						Err(_err) => {
							tracing::debug!(error = ?_err, "TLS handshake failed");
						}
					}
				});
			}
			Some(Err(error)) => {
				tracing::error!(?error, "Failed to accept connection, shutting down");
				return Err(error);
			}
			None => {
				tracing::debug!("Shutdown requested");
				return Ok(());
			}
		}
	}
}

#[cfg(test)]
mod test {
	use super::*;
	use crate::http::{Body, Request, Response};
	use futures_lite::{AsyncReadExt, AsyncWriteExt};

	struct MockServer;
	impl Server for MockServer {
		async fn route<'e: 'r, 'r>(
			&'e self,
			req: Request<'r, '_>,
			_spawner: Spawner<'e>,
		) -> Response<'r> {
			if req.path == "/error" {
				panic!("forced panic");
			}
			Response::ok().with_body(format!("Hello {}", req.path), Body::DEFAULT_CONTENT_TYPE)
		}
	}

	#[cfg(feature = "tls")]
	fn tls_configs() -> (rustls::ServerConfig, rustls::ClientConfig) {
		use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};

		let subject_alt_names = vec!["127.0.0.1".to_string(), "localhost".to_string()];
		let cert = rcgen::generate_simple_self_signed(subject_alt_names).unwrap();
		let cert_der = cert.cert.der().to_vec();
		let key_der = cert.signing_key.serialize_der();

		let certs = vec![CertificateDer::from(cert_der.clone())];
		let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key_der));
		let server_config =
			rustls::ServerConfig::builder_with_provider(crate::server::tls::crypto_provider())
				.with_safe_default_protocol_versions()
				.unwrap()
				.with_no_client_auth()
				.with_single_cert(certs, key)
				.unwrap();

		let mut root_store = rustls::RootCertStore::empty();
		root_store.add(CertificateDer::from(cert_der)).unwrap();
		let client_config =
			rustls::ClientConfig::builder_with_provider(crate::server::tls::crypto_provider())
				.with_safe_default_protocol_versions()
				.unwrap()
				.with_root_certificates(root_store)
				.with_no_client_auth();

		(server_config, client_config)
	}

	#[cfg(feature = "tls")]
	async fn tls_request(
		addr: std::net::SocketAddr,
		client_config: rustls::ClientConfig,
		path: &str,
	) -> String {
		use rustls::pki_types::ServerName;
		use std::sync::Arc;

		let connector = futures_rustls::TlsConnector::from(Arc::new(client_config));
		let stream = async_net::TcpStream::connect(addr).await.unwrap();
		let domain = ServerName::try_from("127.0.0.1").unwrap();
		let mut tls_stream = connector.connect(domain, stream).await.unwrap();

		tls_stream
			.write_all(format!("GET {path} HTTP/1.1\r\nConnection: close\r\n\r\n").as_bytes())
			.await
			.unwrap();

		let mut buf = vec![0u8; 1024];
		let n = tls_stream.read(&mut buf).await.unwrap();
		std::str::from_utf8(&buf[..n]).unwrap().to_string()
	}

	#[test]
	fn test_serve() {
		let bound = crate::server::lifecycle::bind("127.0.0.1:0").unwrap();
		let addr = bound.local_addr();
		let handle = bound.handle();

		let server_thread = std::thread::spawn(move || bound.serve(|| MockServer));

		futures_lite::future::block_on(async {
			let mut stream = async_net::TcpStream::connect(addr).await.unwrap();
			stream
				.write_all(b"GET /serve HTTP/1.1\r\nConnection: close\r\n\r\n")
				.await
				.unwrap();

			let mut buf = vec![0u8; 1024];
			let n = stream.read(&mut buf).await.unwrap();
			let response = std::str::from_utf8(&buf[..n]).unwrap();

			assert!(response.contains("Hello /serve"));
		});

		handle.shutdown();
		server_thread.join().unwrap().unwrap();
	}

	#[test]
	fn test_serve_bind_failure_panics() {
		use std::panic::{AssertUnwindSafe, catch_unwind};

		let _listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
		let addr = _listener.local_addr().unwrap();

		let panic = catch_unwind(AssertUnwindSafe(|| {
			crate::serve(addr, || MockServer);
		}))
		.expect_err("serve should panic when the address is already bound");

		let message = panic
			.downcast_ref::<String>()
			.map(String::as_str)
			.or_else(|| panic.downcast_ref::<&str>().copied())
			.unwrap_or_default();
		assert!(
			message.contains("Failed to bind to socket"),
			"unexpected panic message: {message}"
		);
	}

	#[test]
	#[cfg(feature = "tls")]
	fn test_serve_tls() {
		let (server_config, client_config) = tls_configs();

		let bound = crate::server::lifecycle::bind("127.0.0.1:0").unwrap();
		let addr = bound.local_addr();
		let handle = bound.handle();

		let server_thread =
			std::thread::spawn(move || bound.serve_tls(server_config, || MockServer));

		futures_lite::future::block_on(async {
			let response = tls_request(addr, client_config, "/serve_tls").await;
			assert!(response.contains("Hello /serve_tls"));
		});

		handle.shutdown();
		server_thread.join().unwrap().unwrap();
	}

	#[test]
	#[cfg(feature = "tls")]
	fn test_try_serve_tls_addr_in_use() {
		let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
		let addr = listener.local_addr().unwrap();
		let (server_config, _) = tls_configs();

		let error = crate::server::try_serve_tls(addr, server_config, || MockServer)
			.expect_err("try_serve_tls should fail when the address is already bound");
		assert_eq!(error.kind(), std::io::ErrorKind::AddrInUse);
	}

	#[test]
	#[cfg(feature = "tls")]
	fn test_serve_tls_with_startup() {
		use std::sync::{
			Arc,
			atomic::{AtomicBool, Ordering},
		};

		let (server_config, client_config) = tls_configs();

		let bound = crate::server::lifecycle::bind("127.0.0.1:0").unwrap();
		let addr = bound.local_addr();
		let handle = bound.handle();

		let started = Arc::new(AtomicBool::new(false));
		let started_flag = started.clone();
		let server_thread = std::thread::spawn(move || {
			bound.serve_tls_with_startup(
				server_config,
				|| MockServer,
				move |_server, _spawner, _shutdown| {
					started_flag.store(true, Ordering::SeqCst);
				},
			)
		});

		futures_lite::future::block_on(async {
			let response = tls_request(addr, client_config, "/serve_tls_startup").await;
			assert!(response.contains("Hello /serve_tls_startup"));
		});

		assert!(started.load(Ordering::SeqCst));
		handle.shutdown();
		server_thread.join().unwrap().unwrap();
	}
}
