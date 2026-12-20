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
use tokio::task::JoinHandle;

/// A peer gets this long to complete the TLS handshake and present its token.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
/// Connections allowed to sit in the unauthenticated phase at once. Anything
/// beyond this is refused immediately, so strangers cannot tie up the host.
const MAX_PENDING_HANDSHAKES: usize = 8;
/// Delay before telling a peer its token was wrong.
const BAD_TOKEN_DELAY: Duration = Duration::from_millis(300);

struct ActiveSession {
    cancel: watch::Sender<bool>,
    task: JoinHandle<()>,
}

impl ActiveSession {
    /// Asks the session to end and waits until its pipeline is fully torn down.
    async fn stop(self) {
        let _ = self.cancel.send(true);
        let _ = self.task.await;
    }
}

/// Runs until `shutdown` fires or the endpoint closes.
pub async fn serve(
    endpoint: quinn::Endpoint,
    cfg: Arc<HostConfig>,
    status: SharedStatus,
    mut shutdown: watch::Receiver<bool>,
) -> Result<()> {
    let active: Arc<Mutex<Option<ActiveSession>>> = Arc::default();
    let handshakes = Arc::new(Semaphore::new(MAX_PENDING_HANDSHAKES));

    loop {
        tokio::select! {
            incoming = endpoint.accept() => {
                let Some(incoming) = incoming else { break };
                match handshakes.clone().try_acquire_owned() {
                    Ok(permit) => {
                        tokio::spawn(handle(incoming, permit, cfg.clone(), status.clone(), active.clone()));
                    }
                    Err(_) => incoming.refuse(),
                }
            }
            _ = shutdown.changed() => break,
        }
    }

    if let Some(session) = active.lock().await.take() {
        session.stop().await;
    }
    endpoint.close(0u32.into(), b"host shutting down");
    endpoint.wait_idle().await;
    Ok(())
}

async fn handle(
    incoming: quinn::Incoming,
    permit: OwnedSemaphorePermit,
    cfg: Arc<HostConfig>,
    status: SharedStatus,
    active: Arc<Mutex<Option<ActiveSession>>>,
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
    let mut slot = active.lock().await;
    if let Some(old) = slot.take() {
        old.stop().await;
    }
    let (cancel, cancel_rx) = watch::channel(false);
    let params = SessionParams { conn, ctrl_send, ctrl_recv, client_name: client_name.clone(), request, cfg, status, cancel: cancel_rx };
    let task = tokio::spawn(async move {
        match session::run(params).await {
            Ok(()) => tracing::info!(client = %client_name, "session ended"),
            Err(e) => tracing::warn!(client = %client_name, "session ended: {e:#}"),
        }
    });
    *slot = Some(ActiveSession { cancel, task });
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
    let _ = write_msg(send, &HostMsg::Rejected { reason: reason.to_owned() }).await;
    let _ = send.finish();
    // Give the message a moment to be delivered before the connection goes away.
    let _ = tokio::time::timeout(Duration::from_secs(1), send.stopped()).await;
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
