//! Accepts connections, authenticates them, and runs at most one session.

use crate::config::token_matches;
use crate::session::{self, SessionParams};
use crate::{HostConfig, SharedStatus};
use anyhow::{bail, Context, Result};
use opensky_protocol::msg::{ClientMsg, HostMsg, StreamRequest};
use opensky_protocol::PROTOCOL_VERSION;
use opensky_transport::{read_msg, write_msg};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{watch, Mutex, OwnedSemaphorePermit, Semaphore};
use tokio::task::{JoinHandle, JoinSet};

/// A peer gets this long to complete the TLS handshake and present its token.
pub const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
/// Connections allowed to sit in the unauthenticated phase at once. Anything
/// beyond this is refused immediately, so strangers cannot tie up the host.
const MAX_PENDING_HANDSHAKES: usize = 8;
/// Delay before telling a peer its token was wrong.
const BAD_TOKEN_DELAY: Duration = Duration::from_millis(300);
/// How long a session gets to tear itself down before it is abandoned.
const STOP_TIMEOUT: Duration = Duration::from_secs(10);

struct ActiveSession {
    cancel: watch::Sender<bool>,
    conn: quinn::Connection,
    task: JoinHandle<()>,
}

impl ActiveSession {
    /// Ends the session and waits until its pipeline is fully torn down.
    async fn stop(mut self) {
        let _ = self.cancel.send(true);
        // Closing the connection unblocks anything the session is waiting on
        // from the peer (a write the client is not reading, for instance), so
        // a misbehaving client cannot keep the session — and us — waiting.
        self.conn.close(0u32.into(), b"session ended");
        if tokio::time::timeout(STOP_TIMEOUT, &mut self.task).await.is_err() {
            tracing::error!("a session did not shut down within {STOP_TIMEOUT:?}; abandoning it");
            self.task.abort();
        }
    }
}

#[derive(Default)]
struct State {
    session: Option<ActiveSession>,
    /// Set once the server is shutting down: no further session may start.
    closed: bool,
}

/// Runs until `shutdown` fires or the endpoint closes. When it returns, every
/// connection handler has finished and no session is running.
pub async fn serve(
    endpoint: quinn::Endpoint,
    cfg: Arc<HostConfig>,
    status: SharedStatus,
    mut shutdown: watch::Receiver<bool>,
) -> Result<()> {
    let state: Arc<Mutex<State>> = Arc::default();
    let handshakes = Arc::new(Semaphore::new(MAX_PENDING_HANDSHAKES));
    let mut handlers: JoinSet<()> = JoinSet::new();

    loop {
        tokio::select! {
            incoming = endpoint.accept() => {
                let Some(incoming) = incoming else { break };
                match handshakes.clone().try_acquire_owned() {
                    Ok(permit) => {
                        handlers.spawn(handle(incoming, permit, cfg.clone(), status.clone(), state.clone()));
                    }
                    Err(_) => incoming.refuse(),
                }
            }
            // Reap finished handlers so the set does not grow.
            Some(_) = handlers.join_next(), if !handlers.is_empty() => {}
            _ = shutdown.changed() => break,
        }
    }

    // Shut the door first (under the lock a handler would need to install a
    // session), then stop what is running, then wait for the handlers: any
    // still authenticating are cancelled, and any that got as far as the lock
    // see `closed` and back out.
    let running = {
        let mut state = state.lock().await;
        state.closed = true;
        state.session.take()
    };
    if let Some(session) = running {
        session.stop().await;
    }
    handlers.shutdown().await;
    endpoint.close(0u32.into(), b"host shutting down");
    endpoint.wait_idle().await;
    Ok(())
}

async fn handle(
    incoming: quinn::Incoming,
    permit: OwnedSemaphorePermit,
    cfg: Arc<HostConfig>,
    status: SharedStatus,
    state: Arc<Mutex<State>>,
) {
    let remote = incoming.remote_address();
    let authenticated = tokio::time::timeout(HANDSHAKE_TIMEOUT, async {
        let conn = incoming.await.context("TLS handshake")?;
        let (send, recv, name, request) = authenticate(&conn, &cfg).await?;
        anyhow::Ok((conn, send, recv, name, request))
    })
    .await;
    drop(permit); // authenticated or gone: no longer counts against strangers

    let (conn, ctrl_send, ctrl_recv, client_name, request) = match authenticated {
        Ok(Ok(v)) => v,
        Ok(Err(e)) => {
            tracing::warn!(%remote, "connection rejected: {e:#}");
            return;
        }
        Err(_) => {
            tracing::warn!(%remote, "connection dropped: no valid Hello within {HANDSHAKE_TIMEOUT:?}");
            return;
        }
    };

    // One session at a time. A newly authenticated client takes over: the old
    // session is stopped and fully torn down (capture, encoder, held keys)
    // before the new one starts.
    let mut state = state.lock().await;
    if state.closed {
        conn.close(0u32.into(), b"host shutting down");
        return;
    }
    if let Some(old) = state.session.take() {
        old.stop().await;
    }
    let (cancel, cancel_rx) = watch::channel(false);
    let params = SessionParams {
        conn: conn.clone(),
        ctrl_send,
        ctrl_recv,
        client_name: client_name.clone(),
        request,
        cfg,
        status,
        cancel: cancel_rx,
    };
    let task = tokio::spawn(async move {
        match session::run(params).await {
            Ok(()) => tracing::info!(client = %client_name, "session ended"),
            Err(e) => tracing::warn!(client = %client_name, "session ended: {e:#}"),
        }
    });
    state.session = Some(ActiveSession { cancel, conn, task });
}

/// Reads the client's Hello and checks protocol version and pairing token.
/// Nothing else on the connection is looked at until this succeeds.
async fn authenticate(
    conn: &quinn::Connection,
    cfg: &HostConfig,
) -> Result<(quinn::SendStream, quinn::RecvStream, String, StreamRequest)> {
    let (mut send, mut recv) = conn.accept_bi().await.context("waiting for the control stream")?;
    let hello = read_msg::<ClientMsg>(&mut recv).await.context("reading Hello")?;
    let Some(ClientMsg::Hello { version, token, client_name, request }) = hello else {
        return reject(conn, &mut send, "expected Hello").await;
    };
    if version != PROTOCOL_VERSION {
        let reason = format!("protocol version mismatch (host speaks v{PROTOCOL_VERSION}, client v{version}); update both sides");
        return reject(conn, &mut send, &reason).await;
    }
    if !token_matches(token.expose(), &cfg.token) {
        tokio::time::sleep(BAD_TOKEN_DELAY).await;
        return reject(conn, &mut send, "invalid pairing token").await;
    }
    Ok((send, recv, sanitize_name(&client_name), request))
}

async fn reject<T>(conn: &quinn::Connection, send: &mut quinn::SendStream, reason: &str) -> Result<T> {
    // Bounded by the caller's handshake timeout as well; a peer that will not
    // read its rejection simply gets disconnected.
    let _ = tokio::time::timeout(Duration::from_secs(1), async {
        let _ = write_msg(send, &HostMsg::Rejected { reason: reason.to_owned() }).await;
        let _ = send.finish();
        let _ = send.stopped().await;
    })
    .await;
    conn.close(1u32.into(), b"rejected");
    bail!("{reason}")
}

/// The client name ends up in logs and the menu bar; keep it short and printable.
fn sanitize_name(name: &str) -> String {
    let cleaned: String = name.chars().filter(|c| !c.is_control()).take(64).collect();
    let cleaned = cleaned.trim();
    if cleaned.is_empty() {
        "unnamed client".to_owned()
    } else {
        cleaned.to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::sanitize_name;

    #[test]
    fn client_names_are_sanitized() {
        assert_eq!(sanitize_name("Robbie's MacBook"), "Robbie's MacBook");
        assert_eq!(sanitize_name("  \n"), "unnamed client");
        assert_eq!(sanitize_name("evil\x1b[31mname\r\n"), "evil[31mname");
        assert_eq!(sanitize_name(&"x".repeat(500)).len(), 64);
    }
}
