use moonbeam::server::{Shutdown, bind};
use moonbeam::{Body, Response, Spawner, route, router};
#[cfg(feature = "mt")]
use std::sync::{
	Arc,
	atomic::{AtomicUsize, Ordering},
};
use std::{
	cell::Cell,
	io::{Read, Write},
	thread,
	time::{Duration, Instant},
};

fn request(addr: std::net::SocketAddr, path: &str) -> String {
	let mut stream = std::net::TcpStream::connect_timeout(&addr, Duration::from_secs(2)).unwrap();
	stream
		.set_read_timeout(Some(Duration::from_secs(2)))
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

struct State {
	count: Cell<usize>,
}

fn init_state(state: &State, shutdown: Shutdown, spawner: Spawner) {
	state.count.set(state.count.get() + 1);
	spawner.spawn(async move {
		shutdown.wait().await;
	});
}

#[route]
async fn count(state: &State) -> Response {
	Response::ok().with_body(format!("count={}", state.count.get()), Body::TEXT)
}

router!(StatefulRouter<State> {
	get("/count") => count,
});

#[test]
fn closure_startup_runs_before_request_and_adapts_hook_args() {
	let bound = bind("127.0.0.1:0").unwrap();
	let addr = bound.local_addr();
	let handle = bound.handle();
	let server = thread::spawn(move || {
		bound.serve_with_startup(
			|| {
				StatefulRouter::new(State {
					count: Cell::new(0),
				})
			},
			|router: &StatefulRouter, spawner: Spawner<'_>, shutdown: Shutdown| {
				init_state(&router.0, shutdown, spawner);
			},
		)
	});

	let response = request(addr, "/count");
	assert!(response.contains("count=1"));
	// Startup runs once per server instance, not per connection.
	let response = request(addr, "/count");
	assert!(response.contains("count=1"));

	let shutdown_at = Instant::now();
	handle.shutdown();
	server.join().unwrap().unwrap();
	assert!(shutdown_at.elapsed() < Duration::from_secs(2));
}

// Bare function startup hook matching the closure signature directly.
fn canonical_startup<'exec>(
	router: &'exec CanonicalRouter,
	spawner: Spawner<'exec>,
	shutdown: Shutdown,
) {
	router.0.count.set(router.0.count.get() + 10);
	spawner.spawn(async move {
		shutdown.wait().await;
	});
}

router!(CanonicalRouter<State> {
	get("/count") => count,
});

#[test]
fn bare_function_startup_works() {
	let bound = bind("127.0.0.1:0").unwrap();
	let addr = bound.local_addr();
	let handle = bound.handle();
	let server = thread::spawn(move || {
		bound.serve_with_startup(
			|| {
				CanonicalRouter::new(State {
					count: Cell::new(0),
				})
			},
			canonical_startup,
		)
	});

	let response = request(addr, "/count");
	assert!(response.contains("count=10"));

	handle.shutdown();
	server.join().unwrap().unwrap();
}

#[cfg(feature = "mt")]
#[test]
fn mt_router_runs_startup_once_per_worker_with_shared_state() {
	use moonbeam::server::ThreadCount;

	struct MtState {
		startups: Arc<AtomicUsize>,
	}

	#[route]
	async fn mt_ok(_state: &MtState) -> Response {
		Response::ok()
	}

	router!(MtRouter<MtState> {
		get("/") => mt_ok,
	});

	let state_startups = Arc::new(AtomicUsize::new(0));
	let closure_startups = Arc::new(AtomicUsize::new(0));
	let bound = bind("127.0.0.1:0").unwrap();
	let addr = bound.local_addr();
	let handle = bound.handle();
	let factory_startups = state_startups.clone();
	let hook_startups = closure_startups.clone();
	let server = thread::spawn(move || {
		bound.serve_multi_with_startup(
			ThreadCount::Count(2),
			move || {
				MtRouter::new(MtState {
					startups: factory_startups.clone(),
				})
			},
			move |router: &MtRouter, spawner: Spawner<'_>, shutdown: Shutdown| {
				router.0.startups.fetch_add(1, Ordering::SeqCst);
				hook_startups.fetch_add(1, Ordering::SeqCst);
				spawner.spawn(async move {
					shutdown.wait().await;
				});
			},
		)
	});

	let deadline = Instant::now() + Duration::from_secs(2);
	while closure_startups.load(Ordering::SeqCst) < 2 && Instant::now() < deadline {
		thread::sleep(Duration::from_millis(5));
	}
	assert_eq!(closure_startups.load(Ordering::SeqCst), 2);
	assert_eq!(state_startups.load(Ordering::SeqCst), 2);

	let response = request(addr, "/");
	assert!(response.contains("200 OK"));
	assert_eq!(closure_startups.load(Ordering::SeqCst), 2);
	assert_eq!(state_startups.load(Ordering::SeqCst), 2);

	handle.shutdown();
	server.join().unwrap().unwrap();
}
