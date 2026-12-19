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

pub use crate::http::async_stream::{AsyncStreamWriteFuture, AsyncStreamWriter};
pub use crate::http::sse::SseEvent;
pub use crate::http::{Body, Request, Response};
#[cfg(feature = "mt")]
#[cfg_attr(docsrs, doc(cfg(feature = "mt")))]
pub use crate::server::lifecycle::serve_multi;
#[cfg(all(feature = "tls", feature = "mt"))]
#[cfg_attr(docsrs, doc(cfg(all(feature = "tls", feature = "mt"))))]
pub use crate::server::lifecycle::serve_multi_tls;
#[cfg(feature = "mt")]
#[cfg_attr(docsrs, doc(cfg(feature = "mt")))]
pub use crate::server::mt::ThreadCount;
pub use crate::server::task::Spawner;
#[cfg(feature = "mt")]
#[cfg_attr(docsrs, doc(cfg(feature = "mt")))]
pub use crate::server::try_serve_multi;
#[cfg(all(feature = "mt", feature = "tls"))]
#[cfg_attr(docsrs, doc(cfg(all(feature = "mt", feature = "tls"))))]
pub use crate::server::try_serve_multi_tls;
pub use crate::server::{BoundServer, Server, ServerHandle, Shutdown, bind, serve, try_serve};
#[cfg(feature = "tls")]
#[cfg_attr(docsrs, doc(cfg(feature = "tls")))]
pub use crate::server::{lifecycle::serve_tls, tls::TlsConfig, try_serve_tls};
pub use httparse::Header;

/// Procedural macros to simplify server creation and request extraction.
#[cfg(feature = "macros")]
#[cfg_attr(docsrs, doc(cfg(feature = "macros")))]
pub use moonbeam_attributes::server;
#[cfg(feature = "router")]
#[cfg_attr(docsrs, doc(cfg(feature = "router")))]
pub use moonbeam_attributes::{from_request, middleware, route, router};
