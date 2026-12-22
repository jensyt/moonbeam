use moonbeam::server::{Shutdown, bind, try_serve};
use moonbeam::{Body, Request, Response, Server, Spawner};
#[cfg(feature = "mt")]
use std::sync::atomic::AtomicUsize;
use std::{
	io::{Read, Write},
	net::{SocketAddr, TcpListener as StdTcpListener, TcpStream},
	sync::{
		Arc,
		atomic::{AtomicBool, Ordering},
	},
	thread,
	time::{Duration, Instant},
};

struct HelloServer;

impl Server for HelloServer {
	async fn route<'exec: 'req, 'req>(
		&'exec self,
		req: Request<'req, 'req>,
		_spawner: Spawner<'exec>,
	) -> Response<'req> {
		Response::ok().with_body(format!("Hello {}", req.path), Body::DEFAULT_CONTENT_TYPE)
	}
}

fn request(addr: SocketAddr, path: &str) -> String {
	let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(2)).unwrap();
	stream
		.set_read_timeout(Some(Duration::from_secs(2)))
		.unwrap();
	stream
		.set_write_timeout(Some(Duration::from_secs(2)))
		.unwrap();
	write!(
		stream,
		"GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n"
	)
	.unwrap();
	let mut response = String::new();
	stream.read_to_string(&mut response).unwrap();
	response
}

#[test]
fn port_zero_local_addr_and_handle_shutdown() {
	assert_send::<moonbeam::server::BoundServer>();
	fn assert_send<T: Send>() {}
	fn assert_send_sync<T: Send + Sync>() {}
	assert_send_sync::<moonbeam::server::ServerHandle>();

	let bound = bind("127.0.0.1:0").unwrap();
	let addr = bound.local_addr();
	assert_ne!(addr.port(), 0);
	let handle = bound.handle();
	assert_eq!(handle.local_addr(), addr);
	assert!(!handle.is_shutdown());

	let server = thread::spawn(move || bound.serve(|| HelloServer));
	let response = request(addr, "/lifecycle");
	assert!(response.contains("Hello /lifecycle"));

	handle.shutdown();
	assert!(handle.is_shutdown());
	assert!(handle.shutdown_token().is_shutdown());

	let started = Instant::now();
	let result = server.join().unwrap();
	assert!(result.is_ok());
	assert!(started.elapsed() < Duration::from_secs(2));

	// The listener has been closed.
	assert!(TcpStream::connect_timeout(&addr, Duration::from_millis(200)).is_err());
}

#[test]
fn try_serve_returns_addr_in_use() {
	let listener = StdTcpListener::bind("127.0.0.1:0").unwrap();
	let addr = listener.local_addr().unwrap();
	let err = try_serve(addr, || HelloServer).unwrap_err();
	assert_eq!(err.kind(), std::io::ErrorKind::AddrInUse);
}

struct StartupServer {
	started: Arc<AtomicBool>,
	exited: Arc<AtomicBool>,
}

fn startup_server_hook<'exec>(
	server: &'exec StartupServer,
	spawner: Spawner<'exec>,
	shutdown: Shutdown,
) {
	let started = server.started.clone();
	let exited = server.exited.clone();
	spawner.spawn(async move {
		started.store(true, Ordering::SeqCst);
		shutdown.wait().await;
		exited.store(true, Ordering::SeqCst);
	});
}

impl Server for StartupServer {
	async fn route<'exec: 'req, 'req>(
		&'exec self,
		_req: Request<'req, 'req>,
		_spawner: Spawner<'exec>,
	) -> Response<'req> {
		Response::ok()
	}
}

#[test]
fn startup_task_is_woken_and_exits_on_shutdown() {
	let bound = bind("127.0.0.1:0").unwrap();
	let handle = bound.handle();
	let started = Arc::new(AtomicBool::new(false));
	let exited = Arc::new(AtomicBool::new(false));
	let server_started = started.clone();
	let server_exited = exited.clone();
	let server = thread::spawn(move || {
		bound.serve_with_startup(
			|| StartupServer {
				started: server_started,
				exited: server_exited,
			},
			startup_server_hook,
		)
	});

	let deadline = Instant::now() + Duration::from_secs(2);
	while !started.load(Ordering::SeqCst) && Instant::now() < deadline {
		thread::sleep(Duration::from_millis(5));
	}
	assert!(started.load(Ordering::SeqCst), "startup task did not run");

	handle.shutdown();
	let started_at = Instant::now();
	server.join().unwrap().unwrap();
	assert!(started_at.elapsed() < Duration::from_secs(2));
	assert!(exited.load(Ordering::SeqCst), "startup task was not woken");
}

struct SlowServer {
	entered: Arc<AtomicBool>,
}

fn slow_server_hook<'exec>(
	_server: &'exec SlowServer,
	spawner: Spawner<'exec>,
	shutdown: Shutdown,
) {
	spawner.spawn(async move {
		shutdown.wait().await;
	});
}

impl Server for SlowServer {
	async fn route<'exec: 'req, 'req>(
		&'exec self,
		req: Request<'req, 'req>,
		_spawner: Spawner<'exec>,
	) -> Response<'req> {
		if req.path == "/slow" {
			self.entered.store(true, Ordering::SeqCst);
			async_io::Timer::after(Duration::from_millis(250)).await;
			Response::ok().with_body("done", Body::TEXT)
		} else {
			Response::ok()
		}
	}
}

#[test]
fn in_flight_request_completes_during_drain() {
	let bound = bind("127.0.0.1:0").unwrap();
	let addr = bound.local_addr();
	let handle = bound.handle();
	let entered = Arc::new(AtomicBool::new(false));
	let server_entered = entered.clone();
	let server = thread::spawn(move || {
		bound.serve_with_startup(
			|| SlowServer {
				entered: server_entered,
			},
			slow_server_hook,
		)
	});

	let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(2)).unwrap();
	stream
		.set_read_timeout(Some(Duration::from_secs(2)))
		.unwrap();
	write!(
		stream,
		"GET /slow HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n"
	)
	.unwrap();

	// Wait until the handler has actually started so shutdown cannot win the race.
	let deadline = Instant::now() + Duration::from_secs(2);
	while !entered.load(Ordering::SeqCst) && Instant::now() < deadline {
		thread::sleep(Duration::from_millis(5));
	}
	assert!(entered.load(Ordering::SeqCst), "handler did not start");

	let shutdown_at = Instant::now();
	handle.shutdown();

	let mut response = String::new();
	stream.read_to_string(&mut response).unwrap();
	assert!(response.contains("done"));

	server.join().unwrap().unwrap();
	assert!(shutdown_at.elapsed() >= Duration::from_millis(150));
	assert!(shutdown_at.elapsed() < Duration::from_secs(2));
}

struct SpawnInRouteServer {
	shutdown: Shutdown,
	task_started: Arc<AtomicBool>,
	task_completed: Arc<AtomicBool>,
}

impl Server for SpawnInRouteServer {
	async fn route<'exec: 'req, 'req>(
		&'exec self,
		req: Request<'req, 'req>,
		spawner: Spawner<'exec>,
	) -> Response<'req> {
		if req.path == "/spawn" {
			let shutdown = self.shutdown.clone();
			let task_started = self.task_started.clone();
			let task_completed = self.task_completed.clone();
			spawner.spawn(async move {
				task_started.store(true, Ordering::SeqCst);
				shutdown.wait().await;
				task_completed.store(true, Ordering::SeqCst);
			});
		}
		Response::ok().with_body("spawned", Body::TEXT)
	}
}

#[test]
fn handler_spawned_task_drains_on_shutdown() {
	let bound = bind("127.0.0.1:0").unwrap();
	let addr = bound.local_addr();
	let handle = bound.handle();
	let shutdown = handle.shutdown_token();
	let task_started = Arc::new(AtomicBool::new(false));
	let task_completed = Arc::new(AtomicBool::new(false));
	let server_started = task_started.clone();
	let server_completed = task_completed.clone();
	let server = thread::spawn(move || {
		bound.serve(|| SpawnInRouteServer {
			shutdown,
			task_started: server_started,
			task_completed: server_completed,
		})
	});

	let response = request(addr, "/spawn");
	assert!(response.contains("spawned"));

	let deadline = Instant::now() + Duration::from_secs(2);
	while !task_started.load(Ordering::SeqCst) && Instant::now() < deadline {
		thread::sleep(Duration::from_millis(5));
	}
	assert!(
		task_started.load(Ordering::SeqCst),
		"spawned task did not start"
	);
	assert!(!task_completed.load(Ordering::SeqCst));

	let shutdown_at = Instant::now();
	handle.shutdown();
	server.join().unwrap().unwrap();
	assert!(shutdown_at.elapsed() < Duration::from_secs(2));
	assert!(
		task_completed.load(Ordering::SeqCst),
		"spawned task did not complete during drain"
	);
}

#[test]
fn cloned_handle_shutdown_from_another_thread_stops_listener() {
	let bound = bind("127.0.0.1:0").unwrap();
	let addr = bound.local_addr();
	let handle = bound.handle();
	let remote_handle = handle.clone();
	let server = thread::spawn(move || bound.serve(|| HelloServer));

	let response = request(addr, "/before-shutdown");
	assert!(response.contains("Hello /before-shutdown"));

	let trigger = thread::spawn(move || {
		remote_handle.shutdown();
		assert!(remote_handle.is_shutdown());
		assert!(remote_handle.shutdown_token().is_shutdown());
	});
	trigger.join().unwrap();

	server.join().unwrap().unwrap();
	assert!(handle.is_shutdown());
	assert!(TcpStream::connect_timeout(&addr, Duration::from_millis(200)).is_err());
}

#[cfg(feature = "mt")]
struct CountingServer {
	started: Arc<AtomicUsize>,
}

#[cfg(feature = "mt")]
fn counting_server_hook<'exec>(
	server: &'exec CountingServer,
	spawner: Spawner<'exec>,
	shutdown: Shutdown,
) {
	server.started.fetch_add(1, Ordering::SeqCst);
	spawner.spawn(async move {
		shutdown.wait().await;
	});
}

#[cfg(feature = "mt")]
impl Server for CountingServer {
	async fn route<'exec: 'req, 'req>(
		&'exec self,
		_req: Request<'req, 'req>,
		_spawner: Spawner<'exec>,
	) -> Response<'req> {
		Response::ok().with_body("mt", Body::TEXT)
	}
}

#[cfg(feature = "mt")]
#[test]
fn mt_handle_shutdown_and_per_worker_startup() {
	use moonbeam::server::ThreadCount;

	let bound = bind("127.0.0.1:0").unwrap();
	let addr = bound.local_addr();
	let handle = bound.handle();
	let started = Arc::new(AtomicUsize::new(0));
	let server_started = started.clone();
	let server = thread::spawn(move || {
		bound.serve_multi_with_startup(
			ThreadCount::Count(2),
			move || CountingServer {
				started: server_started.clone(),
			},
			counting_server_hook,
		)
	});

	let deadline = Instant::now() + Duration::from_secs(2);
	while started.load(Ordering::SeqCst) < 2 && Instant::now() < deadline {
		thread::sleep(Duration::from_millis(5));
	}
	assert_eq!(started.load(Ordering::SeqCst), 2);

	let response = request(addr, "/mt");
	assert!(response.contains("mt"));

	let shutdown_at = Instant::now();
	handle.shutdown();
	server.join().unwrap().unwrap();
	assert!(shutdown_at.elapsed() < Duration::from_secs(2));
}

#[cfg(feature = "mt")]
#[test]
fn mt_handler_spawned_task_drains_on_shutdown() {
	use moonbeam::server::ThreadCount;

	let bound = bind("127.0.0.1:0").unwrap();
	let addr = bound.local_addr();
	let handle = bound.handle();
	let shutdown = handle.shutdown_token();
	let task_started = Arc::new(AtomicBool::new(false));
	let task_completed = Arc::new(AtomicBool::new(false));
	let factory_started = task_started.clone();
	let factory_completed = task_completed.clone();
	let server = thread::spawn(move || {
		bound.serve_multi(ThreadCount::Count(2), move || SpawnInRouteServer {
			shutdown: shutdown.clone(),
			task_started: factory_started.clone(),
			task_completed: factory_completed.clone(),
		})
	});

	let response = request(addr, "/spawn");
	assert!(response.contains("spawned"));

	let deadline = Instant::now() + Duration::from_secs(2);
	while !task_started.load(Ordering::SeqCst) && Instant::now() < deadline {
		thread::sleep(Duration::from_millis(5));
	}
	assert!(
		task_started.load(Ordering::SeqCst),
		"spawned task did not start"
	);
	assert!(!task_completed.load(Ordering::SeqCst));

	let shutdown_at = Instant::now();
	handle.shutdown();
	server.join().unwrap().unwrap();
	assert!(shutdown_at.elapsed() < Duration::from_secs(2));
	assert!(
		task_completed.load(Ordering::SeqCst),
		"spawned task did not complete during drain"
	);
}
