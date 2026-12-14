//! Spokes Todo MCP: one self-hosted tree of to-dos served over MCP Streamable HTTP.

pub mod api;
pub mod auth;
pub mod backup;
pub mod config;
pub mod db;
pub mod format;
pub mod guide;
pub mod hints;
pub mod migrate_source;
pub mod model;
pub mod oauth;
pub mod recur;
pub mod server;
pub mod store;
pub mod text;
pub mod tools;

use tokio::net::TcpListener;

/// Serves the app on an already-bound LAN listener, and on the public listener when one is
/// given, until `shutdown` resolves. The public listener is closed when `config.public` is
/// `None` or cannot be served.
pub async fn serve(
    listener: TcpListener,
    public_listener: Option<TcpListener>,
    config: &config::Config,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> anyhow::Result<()> {
    let apps = server::apps(config)?;
    let public = match (public_listener, apps.public) {
        (Some(listener), Some(app)) => Some((listener, app)),
        // No app to serve on it (no settings, or `apps` logged why): the listener is closed.
        _ => None,
    };
    let timer = config
        .backup
        .clone()
        .map(|cfg| backup::spawn(config.db_path.clone(), cfg));
    // One shutdown signal stops both listeners.
    let (stop, stopped) = tokio::sync::watch::channel(false);
    let signal = |mut rx: tokio::sync::watch::Receiver<bool>| async move {
        let _ = rx.wait_for(|stop| *stop).await;
    };
    let lan = axum::serve(listener, apps.lan).with_graceful_shutdown(signal(stopped.clone()));
    let public = public.map(|(listener, app)| {
        axum::serve(listener, app).with_graceful_shutdown(signal(stopped.clone()))
    });
    let trigger = async move {
        shutdown.await;
        let _ = stop.send(true);
    };
    let serving = async {
        match public {
            Some(public) => tokio::try_join!(lan.into_future(), public.into_future()).map(|_| ()),
            None => lan.await,
        }
    };
    tokio::pin!(serving);
    let result = tokio::select! {
        result = &mut serving => result,
        () = trigger => serving.await,
    };
    if let Some(timer) = timer {
        timer.abort();
    }
    result?;
    Ok(())
}
