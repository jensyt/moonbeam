//! Server lifecycle management: binding, serving, and external shutdown handles.
//!
//! # Lifecycle API
//!
//! - [`bind`] binds a TCP listener synchronously and returns a [`BoundServer`].
//! - [`BoundServer`] owns the bound listener and knows the actual local address (useful for port
//!   `0`), can be moved into a thread before serving, and returns `io::Result` from its `serve*`
//!   methods. Its variants are `serve`/`serve_with_startup`, `serve_multi`/
//!   `serve_multi_with_startup` (with `mt`), `serve_tls`/`serve_tls_with_startup` (with `tls`),
//!   and `serve_multi_tls`/`serve_multi_tls_with_startup` (with `mt` + `tls`).
//! - [`ServerHandle`] is a cheap, cloneable, `Send + Sync` external control handle returned by
//!   [`BoundServer::handle`]. It can trigger graceful shutdown from another thread and exposes
//!   the shared [`Shutdown`] token.
//! - `BoundServer::serve*_with_startup` methods accept a startup closure that runs before
//!   connections are accepted. It receives a reference to the server instance, a [`Spawner`], and
//!   a clone of the [`Shutdown`] token. On multi-threaded servers it runs once per worker thread
//!   with that worker's local server instance and spawner.
//! - [`serve`], `serve_tls` (with `tls`), `serve_multi` (with `mt`), and `serve_multi_tls` (with
//!   `mt` + `tls`) combine binding and serving, panicking on binding failure.
//! - [`try_serve`], `try_serve_tls` (with `tls`), `try_serve_multi` (with `mt`), and
//!   `try_serve_multi_tls` (with `mt` + `tls`) combine binding and serving while returning bind
//!   and accept errors as `io::Error` instead of panicking or logging.
//!
//! # Shutdown and signals
//!
//! Shutdown is cooperative and shared through [`Shutdown`]. Triggering shutdown through
//! [`ServerHandle::shutdown`], [`Shutdown::trigger`], or the first OS signal (with `signals`) stops
//! the accept loop, closes the listener, wakes `Shutdown::wait` waiters, and then drains tracked
//! tasks spawned through a [`Spawner`]. A startup hook receives a clone of the token so its
//! background tasks can observe shutdown and exit promptly. Task tracking and draining are always
//! enabled; tasks that do not observe the token are bounded by the internal drain timeout (60
//! seconds).
//!
//! The `signals` feature gates only OS signal handling and the second-signal force override. With
//! `signals` enabled, the first `SIGINT` or `SIGTERM` triggers graceful shutdown and a second signal
//! forces shutdown, aborting the task drain. With `signals` disabled, no OS signal watcher is
//! installed, but programmatic shutdown and task draining still work. See [`Shutdown`] for token
//! semantics.
//!
//! # Legacy entry points
//!
//! The free functions [`serve`], `serve_tls`, `serve_multi`, and `serve_multi_tls` are thin
//! wrappers over [`bind`] and the matching [`BoundServer`] `serve*` method. They accept any
//! `impl std::net::ToSocketAddrs`, bind synchronously **before** constructing the runtime,
//! spawning worker threads, or calling the server factory, and still panic with
//! `"Failed to bind to socket"` if binding fails. Unlike [`BoundServer`]'s `serve*` methods and
//! [`try_serve`], accept errors are logged and not returned. Prefer [`bind`] or [`try_serve`] when
//! you need the bound address, programmatic shutdown, startup hooks, or fallible error handling.
//!
//! # Feature gates
//!
//! | API | Required features |
//! |---|---|
//! | [`bind`], [`BoundServer`], [`ServerHandle`], [`Shutdown`], [`serve`], [`try_serve`], `BoundServer::serve`, `BoundServer::serve_with_startup` | none (available in all feature combinations) |
//! | `serve_tls`, `try_serve_tls`, `BoundServer::serve_tls`, `BoundServer::serve_tls_with_startup` | `tls` |
//! | `serve_multi`, `try_serve_multi`, `BoundServer::serve_multi`, `BoundServer::serve_multi_with_startup` | `mt` |
//! | `serve_multi_tls`, `try_serve_multi_tls`, `BoundServer::serve_multi_tls`, `BoundServer::serve_multi_tls_with_startup` | `mt` + `tls` |

use super::shutdown::Shutdown;
use super::task::Spawner;
use super::{Server, st};
use async_net::TcpListener;
#[cfg(feature = "tls")]
use rustls::ServerConfig;
use std::{
	io,
	net::{SocketAddr, ToSocketAddrs},
};

/// Binds a TCP listener synchronously and returns a [`BoundServer`].
///
/// Binding happens immediately, without creating an executor or calling a server factory, so the
/// actual address (including an OS-assigned port for `"127.0.0.1:0"`) is available before serving.
///
/// # Errors
///
/// Returns an error if resolving or binding the address fails, or if the bound local address
/// cannot be read.
///
/// # Example
/// ```no_run
/// let server = moonbeam::server::bind("127.0.0.1:0").expect("bind failed");
/// println!("listening on {}", server.local_addr());
/// ```
pub fn bind(addr: impl ToSocketAddrs) -> io::Result<BoundServer> {
	let listener = std::net::TcpListener::bind(addr)?;
	let local_addr = listener.local_addr()?;
	let listener = TcpListener::try_from(listener)?;
	let shutdown = Shutdown::new();
	Ok(BoundServer {
		listener,
		addr: local_addr,
		shutdown,
	})
}

/// A server with a bound listener and a known local address.
///
/// Obtained from [`bind`]. The listener is already bound, so [`local_addr`](Self::local_addr) is
/// correct immediately (including the OS-assigned port when binding to port `0`). Call
/// [`handle`](Self::handle) to obtain a [`ServerHandle`] for programmatic shutdown, then consume
/// the `BoundServer` with one of the `serve*` methods. `BoundServer` is `Send`, so it can be moved
/// into another thread before serving.
///
/// All `serve*` methods return `io::Result<()>`, reporting accept failures as errors. Shutdown is
/// cooperative and shared through [`Shutdown`]: triggering it (through [`ServerHandle::shutdown`],
/// [`Shutdown::trigger`], or the first OS signal when the `signals` feature is enabled) stops the
/// accept loop, closes the listener, and drains tracked tasks spawned with a [`Spawner`] before
/// returning. A second signal during drain, when `signals` is enabled, forces shutdown and aborts
/// the drain.
///
/// # Example
///
/// ```no_run
/// use moonbeam::server::bind;
/// use moonbeam::{Request, Response, Server, Spawner};
///
/// struct Hello;
///
/// impl Server for Hello {
///     async fn route<'exec: 'req, 'req>(
///         &'exec self,
///         _req: Request<'req, 'req>,
///         _spawner: Spawner<'exec>,
///     ) -> Response<'req> {
///         Response::ok()
///     }
/// }
///
/// fn main() -> std::io::Result<()> {
///     let bound = bind("127.0.0.1:0")?;
///     let addr = bound.local_addr();
///     let handle = bound.handle();
///     println!("listening on {addr}");
///
///     let server = std::thread::spawn(move || bound.serve(|| Hello));
///     handle.shutdown();
///     server.join().unwrap()?;
///     Ok(())
/// }
/// ```
pub struct BoundServer {
	listener: TcpListener,
	addr: SocketAddr,
	shutdown: Shutdown,
}

impl BoundServer {
	/// Returns the actual bound socket address, including the OS-assigned port for port `0`.
	pub fn local_addr(&self) -> SocketAddr {
		self.addr
	}

	/// Returns a cheap, cloneable external control handle (`Send + Sync`).
	pub fn handle(&self) -> ServerHandle {
		ServerHandle {
			addr: self.addr,
			shutdown: self.shutdown.clone(),
		}
	}

	/// Runs a single-threaded server on this bound listener.
	///
	/// Calls `factory` once to create the server state, then blocks the current thread accepting
	/// connections until shutdown is triggered through [`ServerHandle::shutdown`] or (when the
	/// `signals` feature is enabled) the OS signal handler. Shutdown stops the accept loop, closes
	/// the listener, wakes [`Shutdown`] waiters, spawns no new work, and waits for tracked tasks to
	/// drain (bounded by the internal drain timeout) before returning. Returns an error if accepting
	/// a connection fails.
	pub fn serve<F, T>(self, factory: F) -> io::Result<()>
	where
		F: FnOnce() -> T,
		T: Server,
	{
		st::serve_bound(self.listener, self.shutdown, factory, no_startup)
	}

	/// Runs a single-threaded server with a startup hook on this bound listener.
	///
	/// The `startup` hook runs once before the first connection is accepted. It receives a
	/// reference to the server instance, a [`Spawner`] for the server's executor, and a clone of
	/// its [`Shutdown`] token. Background tasks spawned from the hook are tracked and participate in
	/// graceful drain; tasks that await [`Shutdown::wait`] exit promptly when shutdown is triggered.
	pub fn serve_with_startup<F, T, S>(self, factory: F, startup: S) -> io::Result<()>
	where
		F: FnOnce() -> T,
		T: Server,
		S: for<'exec> FnOnce(&'exec T, Spawner<'exec>, Shutdown),
	{
		st::serve_bound(self.listener, self.shutdown, factory, startup)
	}

	/// Runs a multi-threaded server on this bound listener.
	///
	/// Spawns independent worker threads using Moonbeam's share-nothing model: each worker calls
	/// `factory` to create its own local server state. Each worker drains its own tracked tasks on
	/// shutdown before this method returns. See [`serve_multi`] for details.
	#[cfg(feature = "mt")]
	#[cfg_attr(docsrs, doc(cfg(feature = "mt")))]
	pub fn serve_multi<F, T>(
		self,
		num_threads: super::mt::ThreadCount,
		factory: F,
	) -> io::Result<()>
	where
		F: FnOnce() -> T + Send + Clone,
		T: Server,
	{
		super::mt::serve_multi_bound(
			self.listener,
			num_threads,
			self.shutdown,
			factory,
			no_startup,
		)
	}

	/// Runs a multi-threaded server with a startup hook on this bound listener.
	///
	/// The `startup` hook runs **once per worker thread**, after that worker's `factory` call and
	/// before it accepts connections. Each invocation receives the worker's local server instance,
	/// that worker's [`Spawner`], and a clone of the shared [`Shutdown`] token. The hook itself is
	/// cloned for each worker and must be `Send + Clone`; worker state stays local and does not
	/// need to be `Send`.
	///
	/// This is not a once-per-process hook. Perform process-wide initialization before calling
	/// `serve_multi_with_startup`, or coordinate in the hook with shared state such as an `Arc`,
	/// atomic, barrier, or channel.
	#[cfg(feature = "mt")]
	#[cfg_attr(docsrs, doc(cfg(feature = "mt")))]
	pub fn serve_multi_with_startup<F, T, S>(
		self,
		num_threads: super::mt::ThreadCount,
		factory: F,
		startup: S,
	) -> io::Result<()>
	where
		F: FnOnce() -> T + Send + Clone,
		T: Server,
		S: for<'exec> FnOnce(&'exec T, Spawner<'exec>, Shutdown) + Send + Clone,
	{
		super::mt::serve_multi_bound(self.listener, num_threads, self.shutdown, factory, startup)
	}

	/// Runs a single-threaded HTTPS server on this bound listener.
	///
	/// TLS handshakes run asynchronously in spawned tasks so slow handshakes do not block the accept
	/// loop. Shutdown, draining, and error reporting match [`serve`](Self::serve).
	#[cfg(feature = "tls")]
	#[cfg_attr(docsrs, doc(cfg(feature = "tls")))]
	pub fn serve_tls<F, T>(self, tls_config: ServerConfig, factory: F) -> io::Result<()>
	where
		F: FnOnce() -> T,
		T: Server,
	{
		st::serve_bound_tls(
			self.listener,
			tls_config,
			self.shutdown,
			factory,
			no_startup,
		)
	}

	/// Runs a single-threaded HTTPS server with a startup hook on this bound listener.
	///
	/// The `startup` hook runs once before the first connection is accepted, receiving the server
	/// instance, a [`Spawner`], and a clone of its [`Shutdown`] token.
	#[cfg(feature = "tls")]
	#[cfg_attr(docsrs, doc(cfg(feature = "tls")))]
	pub fn serve_tls_with_startup<F, T, S>(
		self,
		tls_config: ServerConfig,
		factory: F,
		startup: S,
	) -> io::Result<()>
	where
		F: FnOnce() -> T,
		T: Server,
		S: for<'exec> FnOnce(&'exec T, Spawner<'exec>, Shutdown),
	{
		st::serve_bound_tls(self.listener, tls_config, self.shutdown, factory, startup)
	}

	/// Runs a multi-threaded HTTPS server on this bound listener.
	///
	/// Combines the share-nothing worker model of [`serve_multi`](Self::serve_multi) with the
	/// asynchronous TLS handshake handling of [`serve_tls`](Self::serve_tls).
	#[cfg(all(feature = "mt", feature = "tls"))]
	#[cfg_attr(docsrs, doc(cfg(all(feature = "mt", feature = "tls"))))]
	pub fn serve_multi_tls<F, T>(
		self,
		num_threads: super::mt::ThreadCount,
		tls_config: ServerConfig,
		factory: F,
	) -> io::Result<()>
	where
		F: FnOnce() -> T + Send + Clone,
		T: Server,
	{
		super::mt::serve_multi_tls_bound(
			self.listener,
			num_threads,
			tls_config,
			self.shutdown,
			factory,
			no_startup,
		)
	}

	/// Runs a multi-threaded HTTPS server with a startup hook on this bound listener.
	///
	/// Like [`serve_multi_with_startup`](Self::serve_multi_with_startup), the hook runs once per
	/// worker thread with that worker's local server instance and spawner.
	#[cfg(all(feature = "mt", feature = "tls"))]
	#[cfg_attr(docsrs, doc(cfg(all(feature = "mt", feature = "tls"))))]
	pub fn serve_multi_tls_with_startup<F, T, S>(
		self,
		num_threads: super::mt::ThreadCount,
		tls_config: ServerConfig,
		factory: F,
		startup: S,
	) -> io::Result<()>
	where
		F: FnOnce() -> T + Send + Clone,
		T: Server,
		S: for<'exec> FnOnce(&'exec T, Spawner<'exec>, Shutdown) + Send + Clone,
	{
		super::mt::serve_multi_tls_bound(
			self.listener,
			num_threads,
			tls_config,
			self.shutdown,
			factory,
			startup,
		)
	}
}

fn no_startup<'exec, T>(_server: &'exec T, _spawner: Spawner<'exec>, _shutdown: Shutdown) {}

/// A cloneable, thread-safe handle for observing and controlling a bound server.
///
/// The handle is `Send + Sync`, so a test thread or supervisor can call
/// [`shutdown`](Self::shutdown) while another thread is blocked in a `serve*` call. Every clone
/// shares the same [`Shutdown`] token as the [`BoundServer`] and the startup hook.
///
/// # Example
///
/// ```no_run
/// let bound = moonbeam::server::bind("127.0.0.1:0")?;
/// let handle = bound.handle();
/// let token = handle.shutdown_token();
///
/// handle.shutdown();
/// assert!(handle.is_shutdown());
/// assert!(token.is_shutdown());
/// # std::io::Result::Ok(())
/// ```
#[derive(Clone, Debug)]
pub struct ServerHandle {
	addr: SocketAddr,
	shutdown: Shutdown,
}

impl ServerHandle {
	/// Returns the bound socket address.
	pub fn local_addr(&self) -> SocketAddr {
		self.addr
	}

	/// Triggers graceful shutdown.
	///
	/// Idempotent. Wakes the accept loop, startup tasks awaiting the token, and all other
	/// [`Shutdown`] waiters. `serve*` returns only after tracked tasks drain.
	pub fn shutdown(&self) {
		self.shutdown.trigger();
	}

	/// Returns a clone of the shutdown token for awaiting, checking, or triggering shutdown.
	pub fn shutdown_token(&self) -> Shutdown {
		self.shutdown.clone()
	}

	/// Returns `true` if shutdown has been triggered.
	pub fn is_shutdown(&self) -> bool {
		self.shutdown.is_shutdown()
	}
}

/// Starts the server on the specified address using a single-threaded local executor.
///
/// This function blocks the current thread and runs the server loop, driving all incoming async
/// connections concurrently on a single thread. Because it uses a `LocalExecutor`, you can safely
/// use non-Send/Sync types like `Cell` and `RefCell` in your server state.
///
/// For consistency with [`serve_multi`], this function takes a state
/// factory that is called once to create the server state.
///
/// This is a legacy wrapper over [`bind`] and [`BoundServer::serve`]. It accepts any
/// `impl std::net::ToSocketAddrs` and binds synchronously **before** creating the runtime or
/// calling `factory`. Accept errors are logged and not returned. Use [`bind`] or [`try_serve`] for
/// the bound address, programmatic shutdown, startup hooks, and fallible error handling.
///
/// # Panics
/// Panics with `"Failed to bind to socket"` if binding the address fails.
///
/// # Warning
/// CPU-heavy operations or synchronous blocking I/O inside your handlers will block the entire
/// server. Use `blocking::unblock` for these tasks.
///
/// # Example
/// ```no_run
/// use moonbeam::{Server, Request, Response, Spawner, serve};
///
/// struct MyServer;
///
/// impl Server for MyServer {
///     async fn route<'exec: 'req, 'req>(
///         &'exec self,
///         _req: Request<'req, 'req>,
///         _spawner: Spawner<'exec>,
///     ) -> Response<'req> {
///         Response::ok()
///     }
/// }
///
/// serve("127.0.0.1:8080", || MyServer);
/// ```
pub fn serve<F, T>(addr: impl ToSocketAddrs, factory: F)
where
	F: FnOnce() -> T,
	T: Server,
{
	let bound = bind(addr).expect("Failed to bind to socket");
	let _ = bound.serve(factory);
}

/// Serves a single-threaded HTTPS server using TLS.
///
/// Under the hood, TLS handshakes are processed asynchronously in spawned tasks
/// to ensure that the accept loop is not blocked by slow TLS handshakes.
///
/// This is a legacy wrapper over [`bind`] and [`BoundServer::serve_tls`] and requires the `tls`
/// feature. It accepts any `impl std::net::ToSocketAddrs`, binds synchronously before creating the
/// runtime or calling `factory`, and logs accept errors instead of returning them. Use [`bind`] or
/// [`try_serve_tls`] for fallible error handling and programmatic shutdown.
///
/// # Panics
/// Panics with `"Failed to bind to socket"` if binding the address fails.
#[cfg(feature = "tls")]
#[cfg_attr(docsrs, doc(cfg(feature = "tls")))]
pub fn serve_tls<F, T>(addr: impl ToSocketAddrs, tls_config: ServerConfig, factory: F)
where
	F: FnOnce() -> T,
	T: Server,
{
	let bound = bind(addr).expect("Failed to bind to socket");
	let _ = bound.serve_tls(tls_config, factory);
}

/// Starts the server across multiple threads using a "share-nothing" architecture.
///
/// This function blocks the current thread, spawns the requested number of worker threads,
/// and distributes incoming connections across them. To avoid complex synchronization, Moonbeam
/// creates a separate instance of your server state for each thread using the `server` factory
/// closure.
///
/// A startup hook supplied through [`BoundServer::serve_multi_with_startup`] runs
/// once per worker before that worker accepts connections, receiving the worker's local server
/// instance and a clone of the same shared [`Shutdown`] token.
///
/// This is a legacy wrapper over [`bind`] and [`BoundServer::serve_multi`] and requires the `mt`
/// feature. It accepts any `impl std::net::ToSocketAddrs`, binds synchronously **before** spawning
/// workers or calling `factory`, and logs accept errors instead of returning them. Use [`bind`] or
/// [`try_serve_multi`] for fallible error handling and programmatic shutdown.
///
/// # Panics
/// Panics with `"Failed to bind to socket"` if binding the address fails.
///
/// # Example
/// ```no_run
/// use moonbeam::server::{ThreadCount, serve_multi};
/// use moonbeam::{Server, Request, Response, Spawner};
///
/// struct MyServer;
///
/// impl Server for MyServer {
///     async fn route<'exec: 'req, 'req>(
///         &'exec self,
///         _req: Request<'req, 'req>,
///         _spawner: Spawner<'exec>,
///     ) -> Response<'req> {
///         Response::ok()
///     }
/// }
///
/// serve_multi(
///     "127.0.0.1:8080",
///     ThreadCount::Default,
///     || MyServer, // Factory creates a new instance per thread
/// );
/// ```
#[cfg(feature = "mt")]
#[cfg_attr(docsrs, doc(cfg(feature = "mt")))]
pub fn serve_multi<F, T: Server>(
	addr: impl ToSocketAddrs,
	num_threads: super::mt::ThreadCount,
	factory: F,
) where
	F: FnOnce() -> T + Send + Clone,
{
	let bound = bind(addr).expect("Failed to bind to socket");
	let _ = bound.serve_multi(num_threads, factory);
}

/// Serves a multi-threaded HTTPS server using TLS.
///
/// This clones the TLS configuration across multiple worker threads to achieve
/// a share-nothing architecture without locks.
///
/// This is a legacy wrapper over [`bind`] and [`BoundServer::serve_multi_tls`] and requires the
/// `mt` and `tls` features. It accepts any `impl std::net::ToSocketAddrs`, binds synchronously
/// **before** spawning workers or calling `factory`, and logs accept errors instead of returning
/// them. Use [`bind`] or [`try_serve_multi_tls`] for fallible error handling and programmatic
/// shutdown.
///
/// # Panics
/// Panics with `"Failed to bind to socket"` if binding the address fails.
#[cfg(all(feature = "mt", feature = "tls"))]
#[cfg_attr(docsrs, doc(cfg(all(feature = "mt", feature = "tls"))))]
pub fn serve_multi_tls<F, T: Server>(
	addr: impl ToSocketAddrs,
	num_threads: super::mt::ThreadCount,
	tls_config: ServerConfig,
	factory: F,
) where
	F: FnOnce() -> T + Send + Clone,
{
	let bound = bind(addr).expect("Failed to bind to socket");
	let _ = bound.serve_multi_tls(num_threads, tls_config, factory);
}

/// Binds `addr` and runs a single-threaded server, returning errors instead of panicking.
///
/// Unlike [`serve`], bind and accept failures are returned as `io::Error`.
///
/// # Example
///
/// ```no_run
/// use moonbeam::server::try_serve;
/// use moonbeam::{Request, Response, Server, Spawner};
///
/// struct Hello;
///
/// impl Server for Hello {
///     async fn route<'exec: 'req, 'req>(
///         &'exec self,
///         _req: Request<'req, 'req>,
///         _spawner: Spawner<'exec>,
///     ) -> Response<'req> {
///         Response::ok()
///     }
/// }
///
/// fn main() -> std::io::Result<()> {
///     try_serve("127.0.0.1:8080", || Hello)
/// }
/// ```
pub fn try_serve<F, T>(addr: impl ToSocketAddrs, factory: F) -> io::Result<()>
where
	F: FnOnce() -> T,
	T: Server,
{
	bind(addr)?.serve(factory)
}

/// Binds `addr` and runs a single-threaded HTTPS server, returning errors instead of panicking.
///
/// Requires the `tls` feature. Bind and accept failures are returned as `io::Error`.
///
/// # Example
///
/// ```no_run
/// use moonbeam::server::{TlsConfig, try_serve_tls};
/// use moonbeam::{Request, Response, Server, Spawner};
///
/// struct Hello;
///
/// impl Server for Hello {
///     async fn route<'exec: 'req, 'req>(
///         &'exec self,
///         _req: Request<'req, 'req>,
///         _spawner: Spawner<'exec>,
///     ) -> Response<'req> {
///         Response::ok()
///     }
/// }
///
/// fn main() -> std::io::Result<()> {
///     let tls_config = TlsConfig::from_pem("cert.pem", "key.pem")?
///         .into_server_config()?;
///     try_serve_tls("127.0.0.1:4433", tls_config, || Hello)
/// }
/// ```
#[cfg(feature = "tls")]
#[cfg_attr(docsrs, doc(cfg(feature = "tls")))]
pub fn try_serve_tls<F, T>(
	addr: impl ToSocketAddrs,
	tls_config: ServerConfig,
	factory: F,
) -> io::Result<()>
where
	F: FnOnce() -> T,
	T: Server,
{
	bind(addr)?.serve_tls(tls_config, factory)
}

/// Binds `addr` and runs a multi-threaded server, returning errors instead of panicking.
///
/// Requires the `mt` feature. Bind and accept failures are returned as `io::Error`.
///
/// # Example
///
/// ```no_run
/// use moonbeam::server::{ThreadCount, try_serve_multi};
/// use moonbeam::{Request, Response, Server, Spawner};
///
/// struct Hello;
///
/// impl Server for Hello {
///     async fn route<'exec: 'req, 'req>(
///         &'exec self,
///         _req: Request<'req, 'req>,
///         _spawner: Spawner<'exec>,
///     ) -> Response<'req> {
///         Response::ok()
///     }
/// }
///
/// fn main() -> std::io::Result<()> {
///     try_serve_multi("127.0.0.1:8080", ThreadCount::Default, || Hello)
/// }
/// ```
#[cfg(feature = "mt")]
#[cfg_attr(docsrs, doc(cfg(feature = "mt")))]
pub fn try_serve_multi<F, T>(
	addr: impl ToSocketAddrs,
	num_threads: super::mt::ThreadCount,
	factory: F,
) -> io::Result<()>
where
	F: FnOnce() -> T + Send + Clone,
	T: Server,
{
	bind(addr)?.serve_multi(num_threads, factory)
}

/// Binds `addr` and runs a multi-threaded HTTPS server, returning errors instead of panicking.
///
/// Requires the `mt` and `tls` features. Bind and accept failures are returned as `io::Error`.
///
/// # Example
///
/// ```no_run
/// use moonbeam::server::{ThreadCount, TlsConfig, try_serve_multi_tls};
/// use moonbeam::{Request, Response, Server, Spawner};
///
/// struct Hello;
///
/// impl Server for Hello {
///     async fn route<'exec: 'req, 'req>(
///         &'exec self,
///         _req: Request<'req, 'req>,
///         _spawner: Spawner<'exec>,
///     ) -> Response<'req> {
///         Response::ok()
///     }
/// }
///
/// fn main() -> std::io::Result<()> {
///     let tls_config = TlsConfig::from_pem("cert.pem", "key.pem")?
///         .into_server_config()?;
///     try_serve_multi_tls(
///         "127.0.0.1:4433",
///         ThreadCount::Default,
///         tls_config,
///         || Hello,
///     )
/// }
/// ```
#[cfg(all(feature = "mt", feature = "tls"))]
#[cfg_attr(docsrs, doc(cfg(all(feature = "mt", feature = "tls"))))]
pub fn try_serve_multi_tls<F, T>(
	addr: impl ToSocketAddrs,
	num_threads: super::mt::ThreadCount,
	tls_config: ServerConfig,
	factory: F,
) -> io::Result<()>
where
	F: FnOnce() -> T + Send + Clone,
	T: Server,
{
	bind(addr)?.serve_multi_tls(num_threads, tls_config, factory)
}
