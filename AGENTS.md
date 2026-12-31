# Moonbeam Project Context for Agents

## Project Overview
**Moonbeam** is a single-threaded-first, asynchronous HTTP server written in Rust. It prioritizes simplicity and performance by running on a single thread by default, leveraging the `async-io` and `smol` ecosystem. It avoids the complexity of thread synchronization primitives like `Arc` and `Mutex` in favor of a "share-nothing" architecture.

## Tech Stack & Dependencies
- **Runtime**: `async-executor` (LocalExecutor), `async-io`, `futures-lite`.
- **Networking**: `async-net`.
- **Parsing**: `httparse`.
- **Utilities**: `blocking` (for synchronous I/O), `flume` (async-ready channels).
- **Compression**: `flate2` (gzip), `brotli`, `async-compression`.
- **Testing**: `piper` (for mock async streams).
- **Log**: `tracing`.
- **TLS**: `rustls`, `futures-rustls`, `rustls-pemfile` (optional, under `tls` feature).

**CRITICAL**: This project does **NOT** use `tokio`. Do not introduce `tokio` dependencies, `tokio::spawn`, or `#[tokio::main]`. Use `async_io::block_on` or the project's own `serve`/`serve_multi` functions.

## Core Philosophy
1.  **Single-Threaded by Default**: Uses a `LocalExecutor` on the main thread. State can be stored in `RefCell` or `Cell` as no thread-sharing is required.
2.  **Share-Nothing Multi-Threading**: The `mt` feature enables multi-threading by spawning independent server "isolates" on worker threads. Each thread manages its own local executor and server instance.
3.  **Macro-Driven DSL**: Heavy use of procedural macros (`router!`, `#[route]`) to eliminate boilerplate and provide dependency injection for handlers.

## Workspace Structure
- **`moonbeam/`**: Core library.
    - `src/server/st.rs`: Single-threaded runtime implementation (and `serve_tls` if `tls` feature is active).
    - `src/server/mt.rs`: Multi-threaded runtime (requires `mt` feature, and `serve_multi_tls` if `tls` feature is active).
    - `src/server/tls.rs`: Helper module to load TLS configurations from PEM files (requires `tls` feature).
    - `src/server/compress.rs`: Compression middleware.
    - `src/router/`: Routing logic and `PathParams` extraction.
    - `src/http/`: `Request`, `Response`, `Body`, `Cookies`, `Params` (query strings), and `PathIterator`.
    - `src/assets.rs`: Static file serving with validated `AssetPath` decoding, ETag, and MIME detection.
- **`moonbeam-attributes/`**: Procedural macros (`router!`, `#[server]`, `#[route]`, `#[middleware]`).
- **`moonbeam-forms/`**: Crate providing `Form` and `Multipart` extractors for HTML form data. Supports percent-decoded `Cow<str>` values.
- **`moonbeam-serde/`**: Crate providing `Json<T>` and `Form<T>` extractors.

## Key Components

### Routing DSL (`router!`)
The `router!` macro defines the routing tree.
```rust
router!(MyRouter<State> {
    with logger_middleware // Global middleware

    get("/") => index_handler,
    get("/users/:id") => user_handler, // Extracted via PathParams and percent-decoded

    "/api" => {
        with auth_middleware
        post("/submit") => submit_handler,
        _ => ! // 404 for this sub-tree
    }
    _ => not_found_handler // Global 404
});
```

### Handlers & State
Handlers are async functions. The `#[route]` macro allows them to automatically extract data from the request. Supported arguments include:
- `Request`: The raw request object.
- `Spawner`: Allows spawning asynchronous tasks.
- `&State`: A reference to the application state (must be a reference).
- `PathParams<(T1, T2, ...)>`: Extracted path variables (named params percent-decoded; `*rest` params are raw suffixes).
- **Extractors**: Any type implementing `FromRequest`. This allows for flexible, typed body extraction (e.g., `Json<T>`, `Form<T>`).

#### Custom Extractors
Implement `FromRequest` to create custom extractors. Alternatively, you can implement the simpler `FromBody` or `FromState` helper traits for your type and decorate their `impl` blocks with `#[from_request]` to automatically generate the `FromRequest` implementation.

- **`moonbeam-serde`**: Provides `Json<T>` and `Form<T>` for automatic JSON and Form Data parsing. Form data is decoded using lossy UTF-8 conversion.

Handlers can return anything that implements `Into<Response>`, including `Result<T, E>` where both `T` and `E` are `Into<Response>`.

### Middleware
Middleware signatures are simplified via `#[middleware]`:
```rust
#[middleware]
async fn my_middleware(req: Request, spawner: Spawner, state: &State, next: Next) -> Response {
    // next(req) returns a Future<Output = Response>
    next(req).await
}
```

## Development Guidelines
- **Interior Mutability**: Use `std::rc::Rc` and `std::cell::RefCell` for state. Avoid `std::sync` unless explicitly required for cross-thread channels (`flume`).
- **Zero-Copy Header & Request Processing**: `Request::find_header` returns `Option<&[u8]>`. Avoid allocating temporary `String` or `Vec` objects for header inspection. Use slice operations (`trim_ascii()`, `eq_ignore_ascii_case`, byte-splitting) directly on raw byte slices.
- **Flattened Fast Paths**: When selecting among a small, fixed set of choices (e.g. content encodings, method matching, MIME types), prefer direct, flattened conditional checks over collection allocations and search loops in hot request paths.
- **Memory Management**: `moonbeam::serve` and `moonbeam::server::serve_multi` handle the lifetime management of the local executor.
- **Error Handling**: Prefer returning `Response::internal_server_error()` or similar over panicking. The `catchpanic` feature (if enabled) will catch panics in handlers and return a 500 response.

## Testing Strategy
- **Unit Tests**: Use `piper::pipe` to create connected `Reader`/`Writer` pairs to simulate sockets.
- **Mocking**: Handlers can be tested by manually constructing `Request` objects and calling them with necessary arguments (state, spawner).

## Development Workflow
- **Formatting**: Always format code using `cargo fmt`.
- **Testing**: Run tests with `cargo test`. To ensure all features are covered, use `cargo test --all-features`.
- **Documentation**: Generate and view documentation with `cargo doc --open`.
- **Linting**: Use `cargo clippy` to check for idiomatic Rust code.
