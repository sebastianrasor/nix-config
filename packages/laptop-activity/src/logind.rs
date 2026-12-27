use anyhow::Context;
use futures_lite::StreamExt;
use tokio::sync::mpsc;
use zbus::{Connection, Proxy};

pub async fn run(event_tx: mpsc::Sender<bool>) -> anyhow::Result<()> {
    let connection = Connection::system()
        .await
        .context("failed to connect to system D-Bus")?;
    let proxy = Proxy::new(
        &connection,
        "org.freedesktop.login1",
        "/org/freedesktop/login1",
        "org.freedesktop.login1.Manager",
    )
    .await
    .context("failed to create systemd-logind proxy")?;
    let mut stream = proxy
        .receive_signal("PrepareForSleep")
        .await
        .context("failed to subscribe to PrepareForSleep signal")?;

    while let Some(signal) = stream.next().await {
        let sleeping: bool = signal
            .body()
            .deserialize()
            .context("failed to decode PrepareForSleep signal payload")?;
        if event_tx.send(sleeping).await.is_err() {
            return Ok(());
        }
    }

    anyhow::bail!("logind PrepareForSleep signal stream ended")
}
