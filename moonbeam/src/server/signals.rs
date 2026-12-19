//! OS signal handling for graceful shutdown.
//!
//! [`SignalSource`] wraps the optional `async-signal` watcher and drives the shared [`Shutdown`]
//! token. When the `signals` feature is enabled:
//! - The first `SIGINT` or `SIGTERM` triggers graceful shutdown: the accept loop stops, the
//!   listener closes, [`Shutdown`] waiters wake, and tracked tasks drain (bounded by the internal
//!   drain timeout).
//! - A second `SIGINT` or `SIGTERM` while draining forces shutdown and aborts the task drain.
//! - If the signal stream ends before any signal, `drive` logs and returns without triggering
//!   shutdown; if it ends after the first signal, it logs a warning and leaves graceful shutdown
//!   in progress.
//!
//! The `signals` feature gates only this OS signal handling and the second-signal force override.
//! Task tracking and draining are unconditional, and programmatic shutdown through
//! [`ServerHandle`](super::ServerHandle) and [`Shutdown`] works without this feature. When
//! `signals` is disabled, [`SignalSource::drive`] stays pending forever and no OS signal watcher
//! is installed.
//!
//! The runtimes poll [`SignalSource::drive`] alongside the accept/drain lifecycle with `or`,
//! not as a tracked server task, so the signal watcher itself is never part of the task drain.

use super::shutdown::Shutdown;
#[cfg(feature = "signals")]
use crate::tracing;
#[cfg(feature = "signals")]
use async_signal::{Signal, Signals};
#[cfg(feature = "signals")]
use futures_lite::StreamExt;

/// Optional OS signal source that drives the shared [`Shutdown`] token.
///
/// Requires the `signals` feature to register handlers for `SIGINT` and `SIGTERM`. When `signals`
/// is disabled this type still exists, but [`drive`](Self::drive) never resolves and no OS signal
/// watcher is installed. See [`Shutdown`](super::Shutdown) for the token semantics it drives.
pub(in crate::server) struct SignalSource {
	#[cfg(feature = "signals")]
	signals: Signals,
}

impl SignalSource {
	pub(in crate::server) fn new() -> Self {
		#[cfg(feature = "signals")]
		{
			let signals =
				Signals::new([Signal::Int, Signal::Term]).expect("Failed to create signal handler");
			Self { signals }
		}
		#[cfg(not(feature = "signals"))]
		{
			Self {}
		}
	}

	/// Drives `shutdown` in response to OS signals.
	///
	/// With the `signals` feature enabled, the first `SIGINT` or `SIGTERM` triggers graceful
	/// shutdown, and a second signal forces shutdown, aborting task drain. If the signal stream ends
	/// before any signal, this logs and returns without triggering shutdown; if it ends after the
	/// first signal, it logs a warning and leaves graceful shutdown running. Without `signals` this
	/// future is pending forever.
	///
	/// This future should be run alongside the server lifecycle via `or` and must not be tracked
	/// as a server task, otherwise draining would wait for the signal watcher itself.
	pub(in crate::server) async fn drive(self, shutdown: Shutdown) {
		#[cfg(feature = "signals")]
		{
			let mut signals = self.signals;
			let Some(signal) = signals.next().await else {
				tracing::info!("Signal stream ended before shutdown was requested");
				return;
			};
			let _ = &signal;
			tracing::info!(?signal, "Received signal, shutting down");
			shutdown.trigger();

			match signals.next().await {
				Some(signal) => {
					let _ = &signal;
					tracing::warn!(?signal, "Received signal, forcing shutdown");
					shutdown.force();
				}
				None => {
					tracing::warn!("Signal stream ended; continuing graceful shutdown");
				}
			}
		}
		#[cfg(not(feature = "signals"))]
		{
			let _ = shutdown;
			std::future::pending::<()>().await;
		}
	}
}
