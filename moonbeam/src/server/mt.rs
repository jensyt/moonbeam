//! # Multi-Threaded Server (Isolates)
//!
//! This module provides the multi-threaded server implementation for Moonbeam, enabled via the `mt`
//! feature.
//!
//! ## Share-Nothing Multi-Threading
//!
//! Unlike most multi-threaded servers that use shared state protected by locks, Moonbeam uses a
//! "share-nothing" model. Instead of sharing a single server state across all threads, Moonbeam
//! spawns a number of independent worker threads, each with its own local `Server` instance and
//! `LocalExecutor`.
//!
//! ### Key Benefits
//!
//! - **No Locks**: Each thread has its own state copy, eliminating `Mutex` or `RwLock` contention.
//! - **Interior Mutability**: Handlers on each thread can still use `Cell` and `RefCell` for
//!   per-thread state modification.
//! - **Simplified API**: You don't need `Arc` or `Send`/`Sync` bounds for your server state.
//!
//! ### Connection Distribution
//!
//! The main thread runs an acceptance loop that binds to the specified port. When a connection is
//! accepted, it is sent over an asynchronous channel to one of the worker threads, which then
//! handles it locally.
//!
//! ## Startup and shutdown
//!
//! When using a startup hook, each worker calls it once before receiving connections, with that
//! worker's local server instance and a clone of the server's shared [`Shutdown`] token. Shutdown
//! triggered through a [`ServerHandle`](super::ServerHandle) or the OS signal handler stops the
//! main accept loop, closes the listener, and lets every worker drain its own tracked tasks.

use super::shutdown::Shutdown;
use super::signals::SignalSource;
use super::task::{DRAIN_TIMEOUT, Executor, Spawner};
use super::{Server, handle_socket};
use crate::tracing::{self, Instrument};
use async_net::{TcpListener, TcpStream};
use futures_lite::FutureExt;
#[cfg(feature = "tls")]
use rustls::ServerConfig;
use std::io;
use std::net::SocketAddr;
use std::pin::pin;
use std::{num::NonZeroUsize, thread};

#[derive(Default, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(docsrs, doc(cfg(feature = "mt")))]
/// Specifies the number of worker threads to spawn for the multi-threaded server.
pub enum ThreadCount {
	/// Uses the number of available CPU cores (via `std::thread::available_parallelism`), or 1 if
	/// it cannot be determined.
	#[default]
	Default,
	/// Explicitly specifies the number of threads to spawn.
	Count(usize),
}

pub(super) fn serve_multi_bound<F, T: Server, S>(
	listener: TcpListener,
	num_threads: ThreadCount,
	shutdown: Shutdown,
	factory: F,
	startup: S,
) -> io::Result<()>
where
	F: FnOnce() -> T + Send + Clone,
	S: for<'exec> FnOnce(&'exec T, Spawner<'exec>, Shutdown) + Send + Clone,
{
	let _span = tracing::debug_span!("thread", id = "main").entered();
	let num_threads = resolve_thread_count(num_threads);
	tracing::debug!(num_threads, "Starting worker threads");

	thread::scope(|scope| {
		let (send, recv) = flume::bounded::<(TcpStream, SocketAddr)>(num_threads * 100);
		let (done_tx, done_rx) = flume::unbounded::<()>();

		for _i in 0..num_threads {
			let server = factory.clone();
			let startup = startup.clone();
			let recv = recv.clone();
			let shutdown = shutdown.clone();
			let done_tx = done_tx.clone();
			scope.spawn(move || {
				let server = server();
				let executor = pin!(Executor::new());
				// SAFETY: Spawner does not outlive this scope, since handle_socket ensures the
				// 'exec lifetime is shorter than server, which is local.
				let spawner = unsafe { executor.as_ref().spawner() };

				let _span = tracing::debug_span!("thread", id = _i).entered();
				async_io::block_on(executor.run(async {
					startup(&server, spawner, shutdown.clone());
					while let Ok((socket, _addr)) = recv.recv_async().await {
						let _ = socket.set_nodelay(true);
						spawner.spawn(
							handle_socket(socket, &server, spawner)
								.instrument(tracing::info_span!("conn", remote = %_addr)),
						);
					}

					tracing::debug!("Worker thread shutting down");

					spawner
						.drain(DRAIN_TIMEOUT, shutdown.wait_forced())
						.await
						.log();
				}));

				tracing::debug!("Worker thread shut down");
				let _ = done_tx.send(());
			});
		}
		drop(done_tx);
		drop(recv);

		async_io::block_on(async {
			let signals = SignalSource::new();
			let signal_shutdown = shutdown.clone();

			let lifecycle = async {
				let result = accept_loop(listener, send, &shutdown).await;
				// Wake startup tasks and other shutdown waiters
				shutdown.trigger();

				for _ in 0..num_threads {
					if done_rx.recv_async().await.is_err() {
						break;
					}
				}
				result
			};

			let signal = async {
				signals.drive(signal_shutdown).await;
				Ok(())
			};

			lifecycle.or(signal).await
		})
	})
}

fn resolve_thread_count(num_threads: ThreadCount) -> usize {
	match num_threads {
		ThreadCount::Default => thread::available_parallelism()
			.map(NonZeroUsize::get)
			.unwrap_or(1),
		ThreadCount::Count(n) => n,
	}
}

#[cfg(all(feature = "mt", feature = "tls"))]
#[cfg_attr(docsrs, doc(cfg(all(feature = "mt", feature = "tls"))))]
pub(super) fn serve_multi_tls_bound<F, T: Server, S>(
	listener: TcpListener,
	num_threads: ThreadCount,
	tls_config: ServerConfig,
	shutdown: Shutdown,
	factory: F,
	startup: S,
) -> io::Result<()>
where
	F: FnOnce() -> T + Send + Clone,
	S: for<'exec> FnOnce(&'exec T, Spawner<'exec>, Shutdown) + Send + Clone,
{
	use futures_rustls::TlsAcceptor;
	use std::sync::Arc;

	let _span = tracing::debug_span!("thread", id = "main").entered();
	let num_threads = resolve_thread_count(num_threads);
	tracing::debug!(num_threads, "Starting worker threads");

	thread::scope(|scope| {
		let (send, recv) = flume::bounded::<(TcpStream, SocketAddr)>(num_threads * 100);
		let (done_tx, done_rx) = flume::unbounded::<()>();

		let acceptor = TlsAcceptor::from(Arc::new(tls_config));
		for _i in 0..num_threads {
			let server = factory.clone();
			let startup = startup.clone();
			let recv = recv.clone();
			let shutdown = shutdown.clone();
			let done_tx = done_tx.clone();
			let acceptor = acceptor.clone();
			scope.spawn(move || {
				let server = server();
				let executor = pin!(Executor::new());
				// SAFETY: Spawner does not outlive this scope, since handle_socket ensures the
				// 'exec lifetime is shorter than server, which is local.
				let spawner = unsafe { executor.as_ref().spawner() };

				let _span = tracing::debug_span!("thread", id = _i).entered();
				async_io::block_on(executor.run(async {
					startup(&server, spawner, shutdown.clone());
					while let Ok((socket, _addr)) = recv.recv_async().await {
						let _ = socket.set_nodelay(true);
						let acceptor = acceptor.clone();
						let server_ref = &server;
						spawner.spawn(async move {
							match acceptor.accept(socket).await {
								Ok(tls_stream) => {
									handle_socket(tls_stream, server_ref, spawner)
										.instrument(tracing::info_span!("conn", remote = %_addr))
										.await;
								}
								Err(_err) => {
									tracing::debug!(error = ?_err, "TLS handshake failed");
								}
							}
						});
					}

					tracing::debug!("Worker thread shutting down");

					spawner
						.drain(DRAIN_TIMEOUT, shutdown.wait_forced())
						.await
						.log();
				}));

				tracing::debug!("Worker thread shut down");
				let _ = done_tx.send(());
			});
		}
		drop(done_tx);
		drop(recv);

		async_io::block_on(async {
			let signals = SignalSource::new();
			let signal_shutdown = shutdown.clone();

			let lifecycle = async {
				let result = accept_loop(listener, send, &shutdown).await;
				// Wake startup tasks and other shutdown waiters
				shutdown.trigger();

				for _ in 0..num_threads {
					if done_rx.recv_async().await.is_err() {
						break;
					}
				}
				result
			};

			let signal = async {
				signals.drive(signal_shutdown).await;
				Ok(())
			};

			lifecycle.or(signal).await
		})
	})
}

async fn accept_loop(
	listener: TcpListener,
	sender: flume::Sender<(TcpStream, SocketAddr)>,
	shutdown: &Shutdown,
) -> io::Result<()> {
	loop {
		match shutdown.run_until_shutdown(listener.accept()).await {
			Some(Ok(v)) => {
				if let Err(_error) = sender.send_async(v).await {
					tracing::error!(
						error = ?_error,
						"Failed to send socket to thread, shutting down"
					);
					return Ok(());
				}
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

	#[test]
	fn test_serve_multi() {
		let bound = crate::server::bind("127.0.0.1:0").unwrap();
		let addr = bound.local_addr();
		let handle = bound.handle();

		let server_thread = std::thread::spawn(move || {
			bound.serve_multi(crate::server::ThreadCount::Count(2), || MockServer)
		});

		futures_lite::future::block_on(async {
			let mut stream = async_net::TcpStream::connect(addr).await.unwrap();
			stream
				.write_all(b"GET /serve_multi HTTP/1.1\r\nConnection: close\r\n\r\n")
				.await
				.unwrap();

			let mut buf = vec![0u8; 1024];
			let n = stream.read(&mut buf).await.unwrap();
			let response = std::str::from_utf8(&buf[..n]).unwrap();

			assert!(response.contains("Hello /serve_multi"));
		});

		handle.shutdown();
		server_thread.join().unwrap().unwrap();
	}

	#[test]
	fn test_try_serve_multi_addr_in_use() {
		let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
		let addr = listener.local_addr().unwrap();

		let error =
			crate::server::try_serve_multi(addr, crate::server::ThreadCount::Count(2), || {
				MockServer
			})
			.expect_err("try_serve_multi should fail when the address is already bound");
		assert_eq!(error.kind(), std::io::ErrorKind::AddrInUse);
	}

	#[cfg(feature = "tls")]
	mod tls_test {
		use super::*;
		use futures_lite::{AsyncReadExt, AsyncWriteExt};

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
		fn test_serve_multi_tls() {
			let (server_config, client_config) = tls_configs();

			let bound = crate::server::bind("127.0.0.1:0").unwrap();
			let addr = bound.local_addr();
			let handle = bound.handle();

			let server_thread = std::thread::spawn(move || {
				bound.serve_multi_tls(crate::server::ThreadCount::Count(2), server_config, || {
					MockServer
				})
			});

			futures_lite::future::block_on(async {
				let response = tls_request(addr, client_config, "/serve_multi_tls").await;
				assert!(response.contains("Hello /serve_multi_tls"));
			});

			handle.shutdown();
			server_thread.join().unwrap().unwrap();
		}

		#[test]
		fn test_try_serve_multi_tls_addr_in_use() {
			let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
			let addr = listener.local_addr().unwrap();
			let (server_config, _) = tls_configs();

			let error = crate::server::try_serve_multi_tls(
				addr,
				crate::server::ThreadCount::Count(2),
				server_config,
				|| MockServer,
			)
			.expect_err("try_serve_multi_tls should fail when the address is already bound");
			assert_eq!(error.kind(), std::io::ErrorKind::AddrInUse);
		}

		#[test]
		fn test_serve_multi_tls_with_startup() {
			use std::sync::{
				Arc,
				atomic::{AtomicUsize, Ordering},
			};

			let (server_config, client_config) = tls_configs();

			let bound = crate::server::bind("127.0.0.1:0").unwrap();
			let addr = bound.local_addr();
			let handle = bound.handle();

			let started = Arc::new(AtomicUsize::new(0));
			let started_count = started.clone();
			let server_thread = std::thread::spawn(move || {
				bound.serve_multi_tls_with_startup(
					crate::server::ThreadCount::Count(2),
					server_config,
					|| MockServer,
					move |_server, _spawner, _shutdown| {
						started_count.fetch_add(1, Ordering::SeqCst);
					},
				)
			});

			futures_lite::future::block_on(async {
				let response = tls_request(addr, client_config, "/serve_multi_tls_startup").await;
				assert!(response.contains("Hello /serve_multi_tls_startup"));
			});

			handle.shutdown();
			server_thread.join().unwrap().unwrap();
			assert_eq!(started.load(Ordering::SeqCst), 2);
		}
	}
}
