# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added
- `assets::AssetPath`, a validated raw-URL-path handle that decodes and validates path segments once. Callers can inspect `AssetPath::as_path()` and then serve with `AssetPath::get_asset(...)` without decoding again; `assets::get_asset` remains as the decode-and-serve convenience wrapper.

### Changed
- **BREAKING**: `PathIterator` / `Request::url()` now yields decoded path segments without the leading `/` delimiter and preserves empty segments from repeated or trailing separators (for example, `"/path//to/"` yields `"path"`, `""`, `"to"`, `""`). The structural delimiter is stripped before percent-decoding, so an encoded slash (`%2F`) remains part of the segment value.
- **BREAKING**: `assets::get_asset` now treats its `path` argument as a raw URL path and percent-decodes each segment individually, rejecting traversal segments, encoded separators, and NUL bytes before resolving files under the asset root. Callers should pass raw request paths or rest-parameter values without pre-decoding them.

### Security
- Fixed a panic in `router!` rest-parameter extraction (`*path`) and `PathParams` fallback handlers when the first matched rest segment contained a percent-encoded byte, which could be triggered by a single unauthenticated request. Rest parameters are now extracted safely from the raw request path from the first matched non-empty rest segment onward, preserving percent-encoding, repeated separators within the suffix, and the distinction between `%2F` and `/`.

## [0.10.0] - 2026-12-23

### Added
- Lifecycle API: `bind`, `BoundServer`, `ServerHandle`, and `try_serve`, plus feature-gated `try_serve_tls` (`tls`), `try_serve_multi` (`mt`), and `try_serve_multi_tls` (`mt` and `tls`). `bind` returns a `BoundServer` with a known bound address for port `0` and a `ServerHandle` for programmatic graceful shutdown from another thread. `bind` and `try_serve*` return `io::Result` errors instead of panicking on bind failure, and `BoundServer::serve*` returns accept-loop errors as `io::Error`.
- `Shutdown` cooperative shutdown token. `Shutdown::trigger()` triggers graceful shutdown, including from startup hooks or background tasks holding only a token. `BoundServer::serve_with_startup`, `BoundServer::serve_multi_with_startup` (requires `mt`), `BoundServer::serve_tls_with_startup` (requires `tls`), and `BoundServer::serve_multi_tls_with_startup` (requires `mt` and `tls`) accept a startup closure or bare function receiving `&Server`, a `Spawner`, and a `Shutdown` token; multi-threaded variants run the hook once per worker thread with that worker's local instance and spawner.
- Basic background-task example (`examples/basic/src/bin/background.rs`) using startup hooks, `Shutdown`, and `blocking::unblock`, with the `signals` feature enabled in the example crate.

### Changed
- **Breaking**: Reorganized the public module tree. The crate root is now a curated facade: it re-exports only the handler vocabulary (`Body`, `Request`, `Response`, `Server`, `Spawner`), the procedural macros, and `moonbeam::serve`. All other functions and types previously exported at the root level now live in `moonbeam::http::...` and `moonbeam::server`.
- Task tracking and graceful drain are now unconditional (no longer gated on `signals`). The `signals` feature now gates only OS signal handling and the second-signal force-exit override; handle-triggered shutdown drains in `--no-default-features` builds.
- **Breaking**: Legacy `serve`, `serve_tls`, `serve_multi`, and `serve_multi_tls` now accept `impl ToSocketAddrs` instead of `impl AsyncToSocketAddrs`. They bind synchronously before the runtime or worker threads start and before the factory closure runs, so bind failures now panic earlier (still with `"Failed to bind to socket"`).
- **Breaking**: `#[server]` generated wrappers now inherit the decorated function's visibility (previously always `pub(crate)`), and stateful wrappers expose their state as a `pub` tuple field consistent with `router!`.
- `#[server]` now rejects unexpected attribute arguments with a compile error instead of ignoring them.
- **Breaking**: `moonbeam-serde` now gates form and multipart support behind the `forms` feature.

## [0.9.2] - 2026-12-14

### Fixed
- `#[route]` no longer emits an `unreachable_code` warning on newer Rust versions when an extractor's error type is uninhabited (such as `Infallible`).
- `#[route]` handlers no longer obstruct local bindings that share the handler's name. The generated marker type is now an empty braced struct instead of a unit struct, so it only inhabits the type namespace. Handler bodies can now write `let accounts = ...;` inside `async fn accounts` while `router!` keeps referencing the handler as `get("/accounts") => accounts`.
- **Breaking**: handler marker types are empty braced structs, so they are no longer usable as unit-struct *values*. Manually calling a handler now requires `RouteHandler::call(&(accounts {}), ...)` instead of `&accounts`.

## [0.9.1] - 2026-09-24

### Security
- Reject requests with conflicting `Transfer-Encoding` and `Content-Length` headers with `400 Bad Request`, and reject unsupported `Transfer-Encoding` with `411 Length Required`. Also reject requests with conflicting duplicate `Content-Length` headers with `400 Bad Request`.
- Added 30-second read and write timeouts on request body reading and socket writing to protect against Slowloris-style denial of service. Returns `408 Request Timeout` if request body consumption times out.
- Prevented path segment overflow in route matching where request paths with more than 8 segments could match 8-segment routes.
- Prevented potential infinite loops or buffer out-of-bounds panics on malformed/truncated multipart payloads in `moonbeam-forms`.
- `Json<T>` now validates the `Content-Type` header (`application/json` or `*+json`), rejecting invalid or missing content types with `415 Unsupported Media Type`.

### Changed
- Implemented RFC-compliant `Accept-Encoding` header parsing with support for quality values (`q=`), explicit zero weights (`q=0`), `identity`, and wildcard (`*`) fallbacks.
- **Breaking**: Hid `Executor` internals to prevent lifetime bugs, providing `moonbeam::server::task::testing::execute` for test execution instead. This breaking change only affects tests, not production code.

### Fixed
- Fixed `Content-Type` matching for `text/plain` fields in multipart form data (was comparing against typo `text/plan`).

## [0.9.0-2] - 2026-07-07

### Added
- Allow route groups to omit a prefix so you can attach middleware to multiple routes without changing the route prefix

## [0.9.0-1] - 2026-07-30

### Fixed
- Fixed broken versioning on moonbeam-serde crate dependency on moonbeam-forms

## [0.9.0] - 2026-07-30

### Added
- `FromState` trait, allowing synchronous state extraction from the application state reference.
- `#[from_request]` attribute macro to automatically implement `FromRequest` for types implementing `FromBody` or `FromState` on their `impl` blocks.
- Common traits (Clone, Copy, Debug, etc.) to public types where it makes sense.

### Changed
- **BREAKING**: Removed the generic blanket implementation `impl FromRequest for T where T: FromBody`. Custom types implementing `FromBody` must now either implement `FromRequest` directly or use the `#[from_request]` macro on their `impl FromBody` block.
- **BREAKING**: `AsyncFnServer` and `StatelessAsyncFnServer` now require an additional parameter (`LifetimeDummy`) to enforce `'exec: 'req`.
- **BREAKING**: `AsyncFnServer` and `StatelessAsyncFnServer` are no longer exported at the top level, but exported from `moonbeam::server` instead.
- `Server` trait no longer requires `Self: Sized`.

## [0.8.0] - 2026-07-10

### Added
- Native asynchronous response streaming (`Body::AsyncStream`), allowing handlers to stream response data asynchronously without blocking worker threads.
- `async-compression` dependency to support Gzip, Brotli, and Deflate compression of `Body::AsyncStream`.
- Ergonomic `Response::new_from_sse_fn` to easily stream Server-Sent Events (SSE) from an async function.
- A high-level `SseEvent` builder type (`moonbeam::http::SseEvent`) that implements `std::fmt::Display` for spec-compliant serialization.
- Server-Sent Events (SSE) example under `examples/sse`.
- `AsyncFnServer` and `StatelessAsyncFnServer` to make macro-less usage a little easier
- Set MSRV to 1.88.0

### Changed
- **BREAKING**: Require pinning `Executor` to get a `Spawner`, eliminating potential bugs where Spawner points to an invalid `Executor`. See `tests/integration/tests` for examples.
- **BREAKING**: `Response` and `Body` are now `!Send` to allow `Body::AsyncStream` not to be `Send`
- **BREAKING**: `Response` and `Body` now take a lifetime to allow `Body::AsyncStream` to borrow against `Request` and state
- **BREAKING**: `Server` and `RouteHandler` trait lifetimes changed

## [0.7.3] - 2026-06-12

### Fixed
- Removed `route` macro `Instrument` import which could create collisions with user imports.

## [0.7.2] - 2026-06-05

### Added
- Added a tracing example (`examples/tracing`) demonstrating how to integrate `tracing-subscriber` and log requests, route handler spans, and spawned tasks.

### Changed
- Updated tracing to provide more useful information
- Downgraded client errors (e.g. malformed headers) from error to debug log level

## [0.7.1] - 2026-05-25

### Added
- TLS support via `rustls` (behind the `tls` cargo feature). Exposes `serve_tls` and `serve_multi_tls` functions for starting single-threaded or multi-threaded HTTPS servers.
- `moonbeam::TlsConfig` helper to load certificates and private keys from PEM files.
- Support for custom-named generic lifetimes and return types in `#[route]`, `#[server]`, and `#[middleware]` macros. Lifetimes and type parameters on `Request`, `Spawner`, and `State` parameters are dynamically extracted and merged with function generics, preventing unused lifetime warnings.
- Better syntax validation and precise `syn::Error` compiler diagnostics with targeted spans for arguments in `#[route]`, `#[server]`, and `#[middleware]` macros.

### Changed
- Enforced strict parameter order (`Request, Spawner, State, Next`) and reference types for `State` in the `#[middleware]` macro.

## [0.7.0] - 2026-05-21

### Added
- `Spawner` and `Executor` types in `moonbeam::server::task` to manage asynchronous task execution without global state.
- Handlers can now take `Spawner` as an argument to spawn tasks that live as long as the server or less.
- The `#[route]` macro now supports an explicit `state` argument (e.g., `#[route(state = AppState)]`) to support state extractors.

### Changed
- **BREAKING**: Removed the `'static` lifetime requirement from the `Server` trait.
- **BREAKING**: The `Server::route` method now accepts a `Spawner` argument.
- **BREAKING**: `moonbeam::serve` now accepts a factory closure instead of a server instance, matching the signature of `serve_multi`.
- **BREAKING**: `moonbeam::serve` and `moonbeam::serve_multi` no longer require the application state to be `'static`. They no longer leak the server state using `Box::leak`.
- **BREAKING**: `FromRequest` trait now includes an additional lifetime parameter `'s` for the state reference.
- **BREAKING**: `RouteHandler::call` now includes `Spawner` and has updated lifetime bounds.

## [0.6.0] - 2026-05-10

### Added
- Added an iterator for percent-decoded URL path segments (`PathIterator`).
- Added `PercentDecode` and `PercentDecodeExt` for streamlined URL decoding of strings and iterators.

### Changed
- **BREAKING**: `moonbeam::http::Request` now separates the `path` and `query` components. Use `req.path` for the raw path (without query string) and `req.query` for the raw query string.
- **BREAKING**: `moonbeam::http::params::Params` and `moonbeam-forms` now return `Cow<'a, str>` instead of `&str`. This enables proper percent-decoding of values that require allocation (e.g., those containing `+` or `%20`).
- Handle invalid UTF-8 in form data by using lossy decoding in `moonbeam-serde` rather than skipping.

### Fixed
- The above changes were necessary to fix a bug where URL-encoded delimiters (like `%26` for `&`) were incorrectly decoded before splitting path segments and query parameters.

## [0.5.2] - 2026-04-10

### Added
- Support for newtype structs and byte arrays in `moonbeam-serde` form extraction.
- Fixed potential response splitting by sanitizing headers before writing to socket.
- Updated cookie parsing to allow multiple spaces before the name.
- Added default security headers (X-Content-Type-Options, Referrer-Policy).

## [0.5.1] - 2026-04-05

### Changed
- Updated dependency version for `moonbeam-attributes` to `0.2` in `moonbeam` to fix the breaking changes from `0.5.0`.

## [0.5.0] - 2026-04-05

### Added
- **Trait-Based Body Parsing**: Introduced `FromRequest` and `FromBody` traits for flexible, typed request body extraction.
- **Built-in Extractors**: Implemented `FromRequest` for `Params` and `Cookies` in the core `moonbeam` library.
- **Macro Enhancements**: Updated the `#[route]` macro to support asynchronous argument extraction and improved type inference for handler return values.
- **Zero-Copy JSON Support**: New `moonbeam-serde` crate providing a `Json<T>` extractor with support for zero-copy deserialization.
- **HTML Form Support**: New `moonbeam-forms` crate for parsing `application/x-www-form-urlencoded` and `multipart/form-data` (including file uploads).
- **Typed Form Support**: `Form<T>` extractor in `moonbeam-serde` for typed deserialization of URL-encoded and multipart form data, including automatic string-to-number/bool coercion.

### Changed
- **BREAKING**: `moonbeam::http::params::Params::new` now takes `&str` instead of `Cow<'a, str>` and handles percent-decoding internally. Added `into_inner()` to retrieve the decoded string.
- **BREAKING**: `RouteHandler::call` now returns `Response` directly instead of `impl Into<Response>`. This is handled automatically by the `#[route]` macro and only affects manual trait implementations.
- **Fixed Lifetimes**: `Request::find_header` and `Request::cookies` now return references tied to the request buffer (`'buf`) rather than the headers array (`'headers`).
- **Infallible Response**: Added `From<Infallible> for Response` to simplify handlers using infallible extractors.

## [0.4.0] - 2026-03-27

### Changed
- **BREAKING**: `moonbeam::assets::get_asset` is now an `async` function.
- `get_asset` now offloads all blocking filesystem operations to a background thread pool, preventing the main executor from stalling and improving throughput for single-threaded mode by ~66%.

### Added
- "Small file" optimization in `get_asset`: Files under 16KB are now read entirely into memory immediately to avoid streaming overhead.
- Basic performance benchmarks in the `README.md` comparing Moonbeam to Node.js and Rouille.

## [0.3.6] - 2026-03-24

### Added
- **Documentation**: Enhanced `docs.rs` integration. Added `doc_cfg` attributes to all feature-gated APIs, allowing users to see required features directly in the documentation.
- **Internal**: Bumped `moonbeam-attributes` to `v0.1.3` with matching `docs.rs` improvements.

## [0.3.5] - 2026-03-23

### Added
- Initial open source documentation structure.
- Comprehensive `README.md` with motivation and caveats.
- `LICENSE` (MIT).
- `CONTRIBUTING.md`.
- `SECURITY.md` for vulnerability reporting.
- Doc comments for all public APIs in `moonbeam` and `moonbeam-attributes`.
- Examples for stateless, stateful, and multi-threaded server configurations.
