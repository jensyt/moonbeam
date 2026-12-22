#![doc = include_str!("../README.md")]
#![cfg_attr(docsrs, feature(doc_cfg))]

#[cfg(feature = "assets")]
#[cfg_attr(docsrs, doc(cfg(feature = "assets")))]
pub mod assets;
pub mod http;
#[cfg(feature = "router")]
#[cfg_attr(docsrs, doc(cfg(feature = "router")))]
pub mod router;
pub mod server;
#[macro_use]
#[doc(hidden)]
pub mod tracing;

pub use crate::http::{Body, Request, Response};
pub use crate::server::task::Spawner;
pub use crate::server::{Server, serve};

/// Procedural macros to simplify server creation and request extraction.
#[cfg(feature = "macros")]
#[cfg_attr(docsrs, doc(cfg(feature = "macros")))]
pub use moonbeam_attributes::server;
#[cfg(feature = "router")]
#[cfg_attr(docsrs, doc(cfg(feature = "router")))]
pub use moonbeam_attributes::{from_request, middleware, route, router};
