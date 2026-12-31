# Moonbeam

A single-threaded-first async HTTP/1.1 server written in Rust.

Moonbeam is designed to be simple, efficient, and free of synchronization overhead by running on a single thread by default. It leverages the `async-io` and `smol` ecosystem to handle concurrent connections asynchronously. By default, it uses a "share-nothing" architecture, avoiding the need for `Arc`, `Mutex`, or `Send`/`Sync` bounds on your state, though it can easily be extended to multiple threads if desired.

## Motivation
Modern web applications often spend most of their time waiting on I/O (databases, network requests, etc.) rather than performing heavy CPU computation. Moonbeam embraces this by running your application logic on a single thread, utilizing a local executor. This means you can use simple `RefCell` and `Cell` primitives for state management, drastically reducing the cognitive overhead and boilerplate often associated with multi-threaded Rust web frameworks. 

## Critical Considerations

Before building with Moonbeam, it's essential to understand its execution model:

- **No Tokio**: Moonbeam is built on `async-io` and the `smol` ecosystem. **It does not use `tokio` dependencies**. This means no `tokio::spawn`, no `#[tokio::main]`, and no tokio-specific database drivers (unless they support `async-io` or `smol`).
- **Blocking I/O**: Because Moonbeam runs handlers on a `LocalExecutor` on the main thread, any CPU-heavy computation or blocking I/O (like reading a large file synchronously) **will block the entire server**.
  - *Solution*: `smol` supports async I/O via the `blocking::unblock` primitive for offloading heavy tasks to a background thread pool, or you can use the `async_io` crate for native non-blocking operations.

## Features

- **Single-threaded by default**: No `Arc` or `Mutex` needed for shared state.
- **Multi-threaded support**: The `mt` feature spawns worker threads, each with its own state copy.
- **Simple API**: Use the `#[server]` macro to turn functions into server handlers.
- **Routing**: The `router!` macro provides a clean DSL and efficient implementation for nested groups, middleware, path parameters, and wildcards.
- **Typed extractors**: Use `FromRequest`, `FromBody`, and `FromState` traits (with optional `#[from_request]` macro) for zero-copy, asynchronous request parsing and state extraction.
- **Static assets**: Built-in `assets` module with validated per-segment path decoding (`AssetPath`) and `get_asset` for serving files with ETags and MIME type detection.
- **HTTP/1.1**: Persistent connections, chunked transfer encoding, and standard header parsing.
- **Zero-cost extractions**: Efficient parsing of Cookies, Query Parameters, and Bodies.
- **Panic handling**: Optional `catchpanic` feature safely catches panics and returns a 500 error.
- **Response compression**: On-the-fly `compress` support (Gzip, Brotli, Zlib).
- **Graceful shutdown**: Tracks and drains spawned tasks on shutdown. When `signals` is enabled, intercepts SIGINT/SIGTERM (first signal triggers graceful shutdown, second forces exit during drain). Also exposes a `Shutdown` token, startup hooks through `BoundServer::serve*_with_startup`, and a `BoundServer`/`ServerHandle` lifecycle API for programmatic shutdown and background tasks.
- **TLS support**: Secure your server with `rustls` (behind the `tls` feature).
- **Ergonomic SSE**: Server-Sent Events (SSE) for real-time updates.

## Is it fast?

Yes. Moonbeam is designed for high performance with minimal overhead. In simple benchmarks using `wrk` (4 threads, 100 connections, 5 seconds), Moonbeam shows competitive performance for both simple responses and static file serving.

*The below benchmarks were performed on a MacBook Pro (M3 Pro). While these simple tests don't represent real-world application complexity, they demonstrate the efficiency of Moonbeam's core request/response loop.*

### Hello World (Plain Text)

| Framework | Architecture | Requests/sec |
| :--- | :--- | :--- |
| Axum (Tokio) | Multi-threaded | ~216,000 |
| **Moonbeam** | **Multi-Threaded (4 cores)** | **~214,000** |
| **Moonbeam** | **Single-Threaded** | **~211,000** |
| Node.js | Single-Threaded | ~117,000 |
| Rouille | Thread-per-connection | ~93,000 |

### Static File Serving (4KB file)

| Framework | Architecture | Requests/sec |
| :--- | :--- | :--- |
| **Moonbeam** | **Multi-Threaded (4 cores)** | **~73,000** |
| **Moonbeam** | **Single-Threaded** | **~66,000** |
| Axum (Tokio) | Multi-threaded | ~58,000 |
| Rouille | Thread-per-connection | ~56,000 |
| Node.js | Single-Threaded | ~51,000 |

### Build Times & Install Size

Moonbeam also offers relatively fast compilation times and a small disk footprint. For the simple benchmarks:

| Framework | Clean Build Time | Install Size (Avg) |
| :--- | :--- | :--- |
| **Moonbeam** | **~3.2s** | **~870 KB** |
| Axum (Tokio) | ~7.6s | ~1.5 MB |
| Rouille | ~8.9s | ~933 KB |
| Node.js | 0s | ~78 MB |

*Note: The Node.js benchmark does not require any build step and relies entirely on built-in standard library modules. However, the Node.js runtime itself typically requires an installation footprint of around 50–100 MB depending on the platform.*

## Installation

Add `moonbeam` to your `Cargo.toml`:

```toml
[dependencies]
moonbeam = "0.10"
```

## Feature Flags

Moonbeam is configurable via Cargo features. Most users will want the `default` features.

- `default`: Enables `macros`, `assets`, `catchpanic`, `signals`, and `router`.
- `macros`: Enables the `#[server]` attribute macro to easily create `Server` trait implementations.
- `assets`: Exposes the `moonbeam::assets` module for serving static files.
- `signals`: Hooks into OS signals (SIGINT, SIGTERM) to trigger graceful server shutdown.
- `catchpanic`: Wraps your handlers to catch panics gracefully and return `500 Internal Server Error`.
- `tracing`: Instruments the core server loop with `tracing` spans and events.
- `compress`: Enables automatic response compression. (Depends on `flate2` and `brotli`).
- `router`: Enables the routing macros (`#[route]`, `#[middleware]`, and `router!`).
- `mt`: Exposes `serve_multi`, `try_serve_multi`, `BoundServer::serve_multi*`, and `ThreadCount` to run multiple independent server isolates across available CPU cores.
- `tls`: Enables HTTPS support via `rustls`. Exposes `serve_tls`, `try_serve_tls`, `BoundServer::serve_tls*`, and `TlsConfig`; the `serve_multi_tls`/`try_serve_multi_tls`/`BoundServer::serve_multi_tls*` entry points additionally require `mt`.

## Configuration

Moonbeam honors the following environment variables:

- `MOONBEAM_MAX_BODY_SIZE`: Maximum size (in Kilobytes) of an incoming HTTP request body. Defaults to `1024` (1MB). Exceeding this returns a `413 Content Too Large`.

## Examples

The serving entry points and their supporting types — `bind`, `BoundServer`, `ServerHandle`,
`Shutdown`, `serve`, `try_serve`, and the `tls`/`mt` variants `serve_tls`, `serve_multi`,
`serve_multi_tls`, `ThreadCount`, and `TlsConfig` — live in `moonbeam::server`. `moonbeam::serve`
is also re-exported at the crate root for convenience.

### Stateless Server

The simplest way to use Moonbeam.

```rust,no_run
# #[cfg(feature = "macros")] #[allow(dead_code)] mod example {
use moonbeam::{Body, Request, Response, Spawner, server};

#[server(HelloWorld)]
async fn serve(_request: Request, _spawner: Spawner) -> Response {
    Response::ok().with_body("Hello, World!", Body::TEXT)
}

fn main() {
    println!("Running on 127.0.0.1:8080");
    moonbeam::serve("127.0.0.1:8080", || HelloWorld);
}
# } fn main() {}
```

### Stateful Server (Interior Mutability)

Because the executor runs locally, you can use `std::cell::Cell` without `Mutex`.

```rust,no_run
# #[cfg(feature = "macros")] #[allow(dead_code)] mod example {
use std::cell::Cell;
use moonbeam::{Body, Request, Response, Spawner, server};

struct AppState {
    count: Cell<u64>,
}

#[server(CounterServer)]
async fn serve(_req: Request, _spawner: Spawner, state: &AppState) -> Response {
    let count = state.count.get();
    state.count.set(count + 1);
    
    Response::ok().with_body(format!("Request #{}", count), Body::TEXT)
}

fn main() {
    let state = AppState { count: Cell::new(0) };
    moonbeam::serve("127.0.0.1:8080", move || CounterServer(state));
}
# } fn main() {}
```

### Avoiding Macros

If you prefer not to use macros, the same examples above can be easily achieved with only slightly
more boilerplate. Make sure to update `Cargo.toml` to disable default features:

```toml
[dependencies]
moonbeam = { version = "0.10", default-features = false }
```

```rust,no_run
use std::cell::Cell;
use moonbeam::{Body, Request, Response, Spawner, Server};

struct CounterServer {
    count: Cell<u64>,
}

impl Server for CounterServer {
	async fn route<'exec: 'req, 'req>(
		&'exec self,
		_req: Request<'req, 'req>,
		_spawner: Spawner<'exec>,
	) -> Response<'req> {
		let count = self.count.get();
    	self.count.set(count + 1);
    
    	Response::ok().with_body(format!("Request #{}", count), Body::TEXT)
	}
}

fn main() {
    moonbeam::serve("127.0.0.1:8080", || CounterServer { count: Cell::new(0) });
}
```

Or, alternatively:

```rust,no_run
use std::cell::Cell;
use moonbeam::{Body, Request, Response, Spawner, Server};
use moonbeam::server::{AsyncFnServer, LifetimeDummy};

struct CounterServer {
    count: Cell<u64>,
}

async fn route<'exec, 'req>(
	_req: Request<'req, 'req>,
	_spawner: Spawner<'exec>,
	state: &'exec CounterServer,
	_: LifetimeDummy<'exec, 'req>,
) -> Response<'req> {
	let count = state.count.get();
   	state.count.set(count + 1);

   	Response::ok().with_body(format!("Request #{}", count), Body::TEXT)
}

fn main() {
    moonbeam::serve("127.0.0.1:8080", || {
        AsyncFnServer::new(route, CounterServer { count: Cell::new(0) })
    });
}
```

### Multi-threaded "Share-Nothing" Server

Use the `mt` feature flag to scale across multiple CPU cores.

```rust,no_run
# #[cfg(all(feature = "macros", feature = "mt"))] #[allow(dead_code)] mod example {
use moonbeam::server::{ThreadCount, serve_multi};
use moonbeam::{Request, Response, Body, Spawner, server};
use std::sync::atomic::{AtomicUsize, Ordering};

struct WorkerState {
    thread_id: usize,
}

#[server(Worker)]
async fn serve(_req: Request, _spawner: Spawner, state: &WorkerState) -> Response {
    Response::ok().with_body(format!("Hello from thread {}", state.thread_id), Body::TEXT)
}

fn main() {
    // Shared setup logic (runs once on the main thread)
    let next_id = AtomicUsize::new(0);

    serve_multi(
        "127.0.0.1:8080",
        ThreadCount::Default, // One thread per CPU core
        || {
            // This closure runs on each new thread to construct its local state
            let id = next_id.fetch_add(1, Ordering::Relaxed);
            Worker(WorkerState { thread_id: id })
        }
    );
}
# } fn main() {}
```

### HTTPS Server (TLS)

Secure your server using the `tls` feature.

```rust,no_run
# #[cfg(all(feature = "macros", feature = "tls"))] #[allow(dead_code)] mod example {
use moonbeam::server::{TlsConfig, serve_tls};
use moonbeam::{Body, Request, Response, Spawner, server};

#[server(HelloWorld)]
async fn serve(_request: Request, _spawner: Spawner) -> Response {
    Response::ok().with_body("Hello, Secure World!", Body::TEXT)
}

fn main() {
    let tls_config = TlsConfig::from_pem("cert.pem", "key.pem")
        .expect("Failed to load TLS certificates")
        .into_server_config()
        .expect("Failed to create server config");

    println!("Running HTTPS on 127.0.0.1:4433");
    serve_tls("127.0.0.1:4433", tls_config, || HelloWorld);
}
# } fn main() {}
```

### Background Tasks, Startup Hooks, and Lifecycle Control

Use the `BoundServer::serve_with_startup` methods to launch background work once per server
instance before the first request. The startup hook is a closure or bare function taking
`&Server`, a `Spawner` for the server's executor, and a clone of its `Shutdown` token. It runs
synchronously and can spawn async tasks with the spawner. Background tasks should observe the
`Shutdown` token so graceful shutdown is prompt. Tasks that never observe the token or finish
hold the drain open for the full drain timeout (60 seconds).

```rust,no_run
# #[cfg(feature = "macros")] #[allow(dead_code)] mod example {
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
                blocking::unblock(|| thread::sleep(Duration::from_millis(500))).await;
                true
            };
            let stop = async {
                shutdown.wait().await;
                false
            };
            if !futures_lite::future::or(do_tick, stop).await {
                break;
            }
            server.0.ticks.set(server.0.ticks.get() + 1);
        }
    });
}

fn main() {
    let bound = bind("127.0.0.1:8080").expect("Failed to bind to socket");
    bound
        .serve_with_startup(
            || BackgroundServer(AppState { ticks: Cell::new(0) }),
            start_background_work,
        )
        .expect("Server error");
}
# } fn main() {}
```

A closure can capture shared state or adapt an existing function:

```rust,ignore
bound.serve_with_startup(
    || ApiRouter::new(AppState::new()),
    |router: &ApiRouter, spawner: Spawner<'_>, shutdown: Shutdown| {
        background_task(&router.0, spawner, shutdown);
    },
);
```

The `BoundServer::serve_multi_with_startup` and `BoundServer::serve_multi_tls_with_startup` variants
(each requiring the corresponding `mt` / `mt` + `tls` features) run the hook **once per worker
thread**, after that worker's factory call and before it accepts connections. Each
invocation receives that worker's local server instance, local `Spawner`, and a clone of the
shared `Shutdown` token. The hook is cloned per worker and must be `Send + Clone`; worker state
remains local and need not be `Send`.

When the `signals` feature is enabled (as in `examples/basic`), Ctrl+C triggers the same graceful
shutdown path; press it a second time to force exit during drain.

For programmatic control and port-0 binding, use `bind`:

```rust,no_run
use moonbeam::server::bind;
use moonbeam::{Response, Server, Request, Spawner};

struct Hello;

impl Server for Hello {
    async fn route<'exec: 'req, 'req>(
        &'exec self,
        _req: Request<'req, 'req>,
        _spawner: Spawner<'exec>,
    ) -> Response<'req> {
        Response::ok()
    }
}

fn main() -> std::io::Result<()> {
    let bound = bind("127.0.0.1:0")?;
    let addr = bound.local_addr();
    let handle = bound.handle();
    println!("listening on {addr}");

    let server = std::thread::spawn(move || bound.serve(|| Hello));
    // ... make requests to addr, then trigger graceful shutdown from any thread:
    handle.shutdown();
    server.join().unwrap()?;
    Ok(())
}
```

### Native Async Streaming (SSE)

Moonbeam supports native `AsyncRead` response bodies, completely bypassing the background thread pool and allowing highly efficient real-time streaming, like Server-Sent Events (SSE). It includes several helpers to make this easy, like `Response::new_from_sse_fn`.

```rust,no_run
# #[cfg(feature = "macros")] #[allow(dead_code)] mod example {
use moonbeam::http::sse::SseEvent;
use moonbeam::{server, serve, Response, Request, Spawner};

#[server(AsyncStreamServer)]
async fn handler(_request: Request, _spawner: Spawner) -> Response {
    Response::new_from_sse_fn(async |mut writer| {
        writer.write_string(
            SseEvent::new()
                .with_event("ping")
                .with_data("test")
        )
        .await;
    })
}

fn main() {
    serve("127.0.0.1:8080", || AsyncStreamServer);
}
# } fn main() {}
```

### Advanced Routing

The `router!` macro provides a clean domain-specific language for nesting routes and middleware.

```rust,no_run
# #[cfg(feature = "router")] #[allow(dead_code)] mod example {
use moonbeam::{Body, Request, Response, Spawner, route, router, serve, middleware};
use moonbeam::router::PathParams;

struct AppState {
    api_key: String,
}

// Global Middleware
#[middleware]
async fn logger(req: Request, _spawner: Spawner, _state: &AppState, next: Next) -> Response {
    let start = std::time::Instant::now();
    let res = next(req).await;
    println!("{} {} - {:?}", req.method, req.path, start.elapsed());
    res
}

// Scoped Middleware
#[middleware]
async fn require_auth(req: Request, _spawner: Spawner, state: &AppState, next: Next) -> Response {
    if req.find_header("X-Api-Key") == Some(state.api_key.as_bytes()) {
        next(req).await
    } else {
        Response::new_with_code(401).with_body("Unauthorized", Body::TEXT)
    }
}

// Extractor Handler
#[route]
async fn get_user(PathParams(id): PathParams<&str>) -> Response {
    Response::ok().with_body(format!("User ID: {}", id), Body::TEXT)
}

#[route]
async fn not_found() -> Response {
    Response::new_with_code(404).with_body("Not Found", Body::TEXT)
}

fn main() {
    router!(ApiRouter<AppState> {
        with logger

        "/api" => {
            with require_auth
            
            get("/users/:id") => get_user,
            
            // Unmatched /api/* routes to default 404
            _ => !
        }
        
        // Custom 404
        _ => not_found
    });

    let state = AppState { api_key: "secret".to_string() };
    serve("127.0.0.1:8080", move || ApiRouter::new(state));
}
# } fn main() {}
```

### JSON Parsing (Typed Body Extraction)

Use the `moonbeam-serde` crate for flexible, typed body extraction. This supports zero-copy deserialization by borrowing directly from the request buffer.

```rust,ignore
use moonbeam::{Response, route, router, serve};
use moonbeam_serde::Json;
use serde::{Deserialize, Serialize};

#[derive(Debug, Serialize, Deserialize)]
struct User<'a> {
    id: u32,
    name: &'a str, // Borrowed from the request body
}

#[route]
async fn create_user(Json(user): Json<User<'_>>) -> Json<User<'_>> {
    println!("Creating user: {:?}", user);
    Json(user)
}

fn main() {
    router!(ApiRouter {
        post("/users") => create_user
    });

    serve("127.0.0.1:8080", || ApiRouter);
}
```

### HTML Forms (URL-Encoded and Multipart)

Use the `moonbeam-forms` crate to parse incoming form data, including file uploads.

```rust,ignore
use moonbeam::{Body, Response, route, router, serve};
use moonbeam_forms::{FormData, Form};

#[route]
async fn handle_form(form: Form<'_>) -> Response {
    let mut response_text = String::new();
    
    // Find a specific field (iterator for multiple values)
    for data in form.find("username") {
        if let FormData::Text(name) = data {
            response_text.push_str(&format!("Hello, {}!\n", name));
        }
    }
    
    // Handle file uploads
    for data in form.find("profile_pic") {
        if let FormData::File { name, content_type, data } = data {
            response_text.push_str(&format!(
                "Received file: {} ({}) - {} bytes\n",
                name, content_type, data.len()
            ));
        }
    }

    Response::ok().with_body(response_text, Body::TEXT)
}

fn main() {
    router!(App {
        post("/submit") => handle_form,
        // GET params are also accessible via Form
        get("/submit") => handle_form 
    });

    serve("127.0.0.1:8080", || App);
}
```

## Serving Static Files

`get_asset` accepts a raw URL path, percent-decodes each segment individually, and rejects
traversal or encoded separator segments before resolving the file under the asset root.
When a route uses a `*path` rest parameter, pass the raw value directly; rest parameters
preserve percent-encoding.

```rust,no_run
# #[cfg(all(feature = "macros", feature = "assets"))] #[allow(dead_code)] mod example {
use moonbeam::{Request, Response, Spawner, server, assets::get_asset};

#[server(StaticServer)]
async fn serve(req: Request, _spawner: Spawner) -> Response {
    let etag = req.find_header("If-None-Match");
    get_asset(req.path, etag, "./public").await
}

fn main() {
    moonbeam::serve("127.0.0.1:8080", || StaticServer);
}
# } fn main() {}
```

For handlers that need to inspect the validated relative path before serving (for example,
to apply an SPA fallback or custom cache policy), decode it once with `AssetPath` and then
call `AssetPath::get_asset`:

```rust,no_run
# #[cfg(all(feature = "macros", feature = "assets"))] #[allow(dead_code)] mod example {
use moonbeam::{Request, Response, Spawner, server, assets::AssetPath};

#[server(PreparedStaticServer)]
async fn serve(req: Request, _spawner: Spawner) -> Response {
    let etag = req.find_header("If-None-Match");
    match AssetPath::decode(req.path) {
        Some(asset) => asset.get_asset(etag, "./public").await,
        None => Response::not_found(),
    }
}

fn main() {
    moonbeam::serve("127.0.0.1:8080", || PreparedStaticServer);
}
# } fn main() {}
```

## License

This project is licensed under the MIT License.
