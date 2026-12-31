use moonbeam::router::PathParams;
use moonbeam::server::task::testing::execute;
use moonbeam::{Body, Request, Response, Spawner, middleware, route, router};

// --- Handlers ---

#[route]
async fn rest_handler(PathParams(path): PathParams<&str>) -> Response {
	Response::ok().with_body(path, Body::DEFAULT_CONTENT_TYPE)
}

#[route]
async fn mixed_handler(PathParams((id, path)): PathParams<(&str, &str)>) -> Response {
	Response::ok().with_body(
		format!("id: {}, path: {}", id, path),
		Body::DEFAULT_CONTENT_TYPE,
	)
}

#[middleware]
async fn passthrough<S>(req: Request, _spawner: Spawner, _state: &S, next: Next) -> Response {
	next(req).await
}

// --- Router Definition ---

router! {
	RestRouter {
		get("/static/*path") => rest_handler,
		get("/users/:id/files/*path") => mixed_handler
	}
}

// --- Tests ---

#[test]
fn test_rest_param() {
	let router = RestRouter::new();

	// Test /static/foo/bar
	let req = Request::new("GET", "/static/foo/bar", &[], &[]);
	execute(
		&router,
		req,
		|res| {
			assert_eq!(res.status, 200);
			// Body should be "foo/bar"
			if let Some(Body::Immediate(data)) = res.body {
				assert_eq!(String::from_utf8_lossy(&data), "foo/bar");
			} else {
				panic!("Expected immediate body");
			}
		},
		|_| {},
	);
}

#[test]
fn test_mixed_rest_param() {
	let router = RestRouter::new();

	// Test /users/123/files/a/b/c
	let req = Request::new("GET", "/users/123/files/a/b/c", &[], &[]);
	execute(
		&router,
		req,
		|res| {
			assert_eq!(res.status, 200);
			// Body should be "id: 123, path: a/b/c"
			if let Some(Body::Immediate(data)) = res.body {
				assert_eq!(String::from_utf8_lossy(&data), "id: 123, path: a/b/c");
			} else {
				panic!("Expected immediate body");
			}
		},
		|_| {},
	);
}

#[test]
fn test_rest_param_with_separators() {
	let router = RestRouter::new();

	// Test /static/foo//bar
	let req = Request::new("GET", "/static/foo//bar", &[], &[]);
	execute(
		&router,
		req,
		|res| {
			assert_eq!(res.status, 200);
			// Body should be "foo//bar" (preserving original separators)
			if let Some(Body::Immediate(data)) = res.body {
				assert_eq!(String::from_utf8_lossy(&data), "foo//bar");
			} else {
				panic!("Expected immediate body");
			}
		},
		|_| {},
	);
}

#[test]
fn test_long_rest_param() {
	let router = RestRouter::new();

	// Test path with > 8 segments to verify the fix for long paths
	// /static/1/2/3/4/5/6/7/8/9/10 (11 segments total)
	let req = Request::new("GET", "/static/1/2/3/4/5/6/7/8/9/10", &[], &[]);
	execute(
		&router,
		req,
		|res| {
			assert_eq!(res.status, 200);

			if let Some(Body::Immediate(data)) = res.body {
				assert_eq!(String::from_utf8_lossy(&data), "1/2/3/4/5/6/7/8/9/10");
			} else {
				panic!("Expected immediate body");
			}
		},
		|_| {},
	);
}

router! {
	RootRestRouter {
		get("/*path") => rest_handler
	}
}

router! {
	FallbackRouter {
		_ => rest_handler
	}
}

router! {
	PrefixedFallbackRouter {
		"/api" => {
			_ => rest_handler
		}
	}
}

router! {
	DeepRestRouter {
		get("/a/b/c/d/e/f/g/h/*path") => rest_handler
	}
}

router! {
	MiddlewareRestRouter {
		with passthrough
		get("/static/*path") => rest_handler
	}
}

fn assert_rest_body(router: &impl moonbeam::Server, path: &str, expected: &str) {
	let req = Request::new("GET", path, &[], &[]);
	execute(
		router,
		req,
		|res| {
			assert_eq!(res.status, 200, "unexpected status for {}", path);
			if let Some(Body::Immediate(data)) = res.body {
				assert_eq!(
					String::from_utf8_lossy(&data),
					expected,
					"unexpected body for {}",
					path
				);
			} else {
				panic!("Expected immediate body for {}", path);
			}
		},
		|_| {},
	);
}

#[test]
fn test_root_rest_param() {
	let router = RootRestRouter::new();

	assert_rest_body(&router, "/assets/app.js", "assets/app.js");
	assert_rest_body(&router, "/%61ssets/app.js", "%61ssets/app.js");
	assert_rest_body(
		&router,
		"/%2e%2e/%2e%2e/etc/passwd",
		"%2e%2e/%2e%2e/etc/passwd",
	);

	// Raw rest values distinguish an encoded slash from a path separator.
	assert_rest_body(&router, "/a/b/c", "a/b/c");
	assert_rest_body(&router, "/a%2Fb/c", "a%2Fb/c");
}

#[test]
fn test_rest_param_percent_encoding() {
	let router = RestRouter::new();

	// Percent-encoded first rest segment must not panic and must remain raw.
	assert_rest_body(&router, "/static/%61ssets/app.js", "%61ssets/app.js");
	assert_rest_body(&router, "/static/foo%20bar/baz", "foo%20bar/baz");

	// Encoded traversal segments are preserved for the handler to decode and validate.
	assert_rest_body(
		&router,
		"/static/%2e%2e/%2e%2e/etc/passwd",
		"%2e%2e/%2e%2e/etc/passwd",
	);

	// Encoded slashes and mixed encoded/plain segments remain distinct.
	assert_rest_body(&router, "/static/a%2Fb/c", "a%2Fb/c");

	// Encoding in the matched literal prefix must not affect the rest offset.
	assert_rest_body(&router, "/st%61tic/foo//bar", "foo//bar");

	// Rest paths longer than the segment buffer still work when the first rest
	// segment requires decoding.
	assert_rest_body(
		&router,
		"/static/%61/2/3/4/5/6/7/8/9/10",
		"%61/2/3/4/5/6/7/8/9/10",
	);

	// Zero rest segments and trailing separators.
	assert_rest_body(&router, "/static", "");
	assert_rest_body(&router, "/static/", "");
	assert_rest_body(&router, "/static/foo/", "foo/");

	// Repeated separators before the first matched rest segment are skipped,
	// while separators within the suffix are preserved.
	assert_rest_body(&router, "/static//foo//bar", "foo//bar");

	// Named parameter plus percent-encoded rest; named params are decoded while
	// rest remains raw.
	assert_rest_body(
		&router,
		"/users/123/files/%61%2Fb/c",
		"id: 123, path: %61%2Fb/c",
	);
	assert_rest_body(
		&router,
		"/users/%31%32%33/files/%61%2Fb/c",
		"id: 123, path: %61%2Fb/c",
	);

	// Multi-byte UTF-8 before the rest suffix must not skew byte offsets.
	assert_rest_body(&router, "/users/café/files/%61", "id: café, path: %61");
}

#[test]
fn test_fallback_rest_param_percent_encoding() {
	let router = FallbackRouter::new();

	assert_rest_body(&router, "/plain/path", "plain/path");
	assert_rest_body(&router, "/", "");
	assert_rest_body(&router, "/%61ssets/app.js", "%61ssets/app.js");
	assert_rest_body(
		&router,
		"/%2e%2e/%2e%2e/etc/passwd",
		"%2e%2e/%2e%2e/etc/passwd",
	);
	assert_rest_body(&router, "/%61%2Fb/c", "%61%2Fb/c");
}

#[test]
fn test_prefixed_fallback_rest_param_percent_encoding() {
	let router = PrefixedFallbackRouter::new();

	assert_rest_body(&router, "/api", "");
	assert_rest_body(&router, "/api/plain/path", "plain/path");
	assert_rest_body(&router, "/api/%61bc/def", "%61bc/def");
	assert_rest_body(&router, "/api/%61%2Fb/c", "%61%2Fb/c");
}

#[test]
fn test_deep_rest_param() {
	let router = DeepRestRouter::new();

	assert_rest_body(&router, "/a/b/c/d/e/f/g/h", "");
	assert_rest_body(&router, "/a/b/c/d/e/f/g/h/%61/def", "%61/def");
}

#[test]
fn test_rest_param_with_middleware() {
	let router = MiddlewareRestRouter::new();

	assert_rest_body(&router, "/static/%61%2Fb/c", "%61%2Fb/c");
}
