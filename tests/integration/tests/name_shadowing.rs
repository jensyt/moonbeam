//! Regression test: a handler must be usable in `router!` by name while local bindings inside the
//! handler may reuse that same name.
//!
//! `#[route]` used to generate a *unit struct* named after the function, which put the name into
//! the value namespace. That made `let accounts = ...;` inside `async fn accounts` resolve as a
//! unit-struct pattern instead of a new binding (E0308). The marker is now an empty *braced*
//! struct, so it only lives in the type namespace.

use moonbeam::{Body, Request, Response, route, router, server::task::testing::execute};

struct Account {
	name: &'static str,
}

fn load_accounts() -> Vec<Account> {
	vec![Account { name: "alice" }, Account { name: "bob" }]
}

// --- Handlers ---

/// The handler name collides with a local binding inside its own body.
#[route]
async fn accounts(_req: Request) -> Response {
	let accounts = load_accounts();
	let accounts = accounts.len();
	Response::ok().with_body(format!("{} accounts", accounts), Body::DEFAULT_CONTENT_TYPE)
}

/// Same, but the marker name is also shadowed by a `match` binding and a closure argument.
#[route]
async fn users(_req: Request) -> Response {
	let users = load_accounts();
	let labels = users
		.iter()
		.map(|users| users.name)
		.collect::<Vec<_>>()
		.join(",");
	match users.len() {
		0 => Response::ok().with_body("0 ()", Body::DEFAULT_CONTENT_TYPE),
		users => Response::ok().with_body(
			format!("{} ({})", labels, users),
			Body::DEFAULT_CONTENT_TYPE,
		),
	}
}

#[route]
async fn plain(_req: Request) -> Response {
	Response::ok().with_body("plain", Body::DEFAULT_CONTENT_TYPE)
}

// --- Module-qualified handlers ---

mod api {
	use super::*;

	#[route]
	pub async fn accounts(_req: Request) -> Response {
		let accounts = load_accounts();
		Response::ok().with_body(
			format!("{} module accounts", accounts.len()),
			Body::DEFAULT_CONTENT_TYPE,
		)
	}

	#[route]
	pub async fn nested(_req: Request) -> Response {
		Response::ok().with_body("nested", Body::DEFAULT_CONTENT_TYPE)
	}
}

// --- Router ---

router! {
	ShadowingRouter {
		get("/accounts") => accounts,
		get("/users") => users,
		get("/plain") => plain,
		get("/api/accounts") => api::accounts,
		get("/api/nested") => api::nested,
	}
}

// --- Tests ---

fn get(path: &str) -> (u16, String) {
	let router = ShadowingRouter::new();
	let req = Request::new("GET", path, &[], &[]);
	let mut status = 0;
	let mut body = String::new();
	execute(
		&router,
		req,
		|res| {
			status = res.status;
			body = match res.body {
				Some(Body::Immediate(data)) => String::from_utf8_lossy(&data).into_owned(),
				_ => panic!("expected immediate body"),
			};
		},
		|_| {},
	);
	(status, body)
}

#[test]
fn handler_name_reusable_as_local_binding() {
	let (status, body) = get("/accounts");
	assert_eq!(status, 200);
	assert_eq!(body, "2 accounts");
}

#[test]
fn handler_name_reusable_in_match_and_closure_bindings() {
	let (status, body) = get("/users");
	assert_eq!(status, 200);
	assert_eq!(body, "alice,bob (2)");
}

#[test]
fn router_still_dispatches_by_handler_name() {
	let (status, body) = get("/plain");
	assert_eq!(status, 200);
	assert_eq!(body, "plain");
}

#[test]
fn module_qualified_handler_reference() {
	let (status, body) = get("/api/accounts");
	assert_eq!(status, 200);
	assert_eq!(body, "2 module accounts");
}

#[test]
fn module_qualified_handler_reference_plain() {
	let (status, body) = get("/api/nested");
	assert_eq!(status, 200);
	assert_eq!(body, "nested");
}
