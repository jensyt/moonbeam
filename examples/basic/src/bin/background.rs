use moonbeam::server::{Shutdown, bind};
use moonbeam::{Body, Request, Response, Spawner, server};
use std::{cell::Cell, thread, time::Duration};

struct AppState {
	ticks: Cell<u64>,
}

#[server(BackgroundServer)]
async fn handle(_req: Request, _spawner: Spawner, state: &AppState) -> Response {
	Response::ok().with_body(format!("ticks={}", state.ticks.get()), Body::TEXT)
}

fn start_background_work<'exec>(
	server: &'exec BackgroundServer,
	spawner: Spawner<'exec>,
	shutdown: Shutdown,
) {
	spawner.spawn(async move {
		loop {
			let do_tick = async {
				blocking::unblock(|| {
					// Simulate periodic synchronous work
					thread::sleep(Duration::from_millis(500));
				})
				.await;
				true
			};
			let stop = async {
				shutdown.wait().await;
				false
			};
			if !futures_lite::future::or(do_tick, stop).await {
				println!("Background task got shutdown signal, cleaning up");
				break;
			}
			server.0.ticks.set(server.0.ticks.get() + 1);
		}
	});
}

fn main() {
	println!("Running on 127.0.0.1:7465. Press Ctrl+C to exit");
	let bound = bind("127.0.0.1:7465").expect("Failed to bind to socket");
	bound
		.serve_with_startup(
			|| {
				BackgroundServer(AppState {
					ticks: Cell::new(0),
				})
			},
			start_background_work,
		)
		.expect("Server error");
}
