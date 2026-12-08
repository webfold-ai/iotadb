//! Stop accepting first, then retain connection tasks through response writes, bounded by timeout.
//! Uses the existing servelet HTTP parser/writer for both plaintext and TLS.
use iotadb::http_stack::{serve_connection, Router};
use std::{
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{net::TcpListener, sync::watch, task::JoinSet};

pub async fn serve(
    addr: (String, u16),
    router: Router,
    tls: Option<Arc<rustls::ServerConfig>>,
    mut stop: watch::Receiver<bool>,
    timeout: Duration,
) -> std::io::Result<()> {
    let listener = TcpListener::bind(addr).await?;
    let mut connections = JoinSet::new();
    // An accept error is this listener's trouble, not a reason to end the server: the guard writes
    // at most one line per interval (plus one when it clears) and returns the back-off.
    let mut guard = iotadb::accept::AcceptGuard::new("HTTP");
    loop {
        tokio::select! {
            biased;
            _ = stop.changed() => break,
            accepted = listener.accept() => {
                let (stream, peer) = match accepted {
                    Ok(a) => {
                        guard.on_success(Instant::now(), &mut iotadb::accept::stderr_sink());
                        a
                    }
                    Err(e) => {
                        let wait = guard.on_error(Instant::now(), &e, &mut iotadb::accept::stderr_sink());
                        // Select the stop during the back-off: a 1 s ceiling must not delay a shutdown.
                        if iotadb::accept::backoff_or_stop(wait, &mut stop).await {
                            break;
                        }
                        continue;
                    }
                };
                let _ = stream.set_nodelay(true);
                let router = router.clone();
                let tls = tls.clone();
                connections.spawn(async move {
                    if let Some(config) = tls {
                        if let Ok(stream) = tokio_rustls::TlsAcceptor::from(config).accept(stream).await {
                            serve_connection(stream, router, Some(peer)).await;
                        }
                    } else { serve_connection(stream, router, Some(peer)).await; }
                });
            }
            Some(_) = connections.join_next(), if !connections.is_empty() => {}
        }
    }
    drop(listener);
    let _ = tokio::time::timeout(timeout, async {
        while connections.join_next().await.is_some() {}
    })
    .await;
    // JoinSet drops/aborts any remaining tasks after the timeout, including stalled TLS handshakes.
    Ok(())
}

pub async fn signal() -> std::io::Result<()> {
    #[cfg(unix)]
    {
        let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
        let mut int = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())?;
        tokio::select! { _ = term.recv() => {}, _ = int.recv() => {} }
        Ok(())
    }
    #[cfg(not(unix))]
    {
        tokio::signal::ctrl_c().await
    }
}
