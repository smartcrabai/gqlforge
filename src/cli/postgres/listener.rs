use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use anyhow::anyhow;
use dashmap::DashMap;
use dashmap::mapref::entry::Entry;
use futures_util::stream;
use gqlrs_value::ConstValue;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::broadcast;
use tokio_postgres::{AsyncMessage, Client, Connection};
use tracing::{debug, error, info, trace, warn};

use crate::core::config::PostgresPayloadType;
use crate::core::postgres::{PostgresListenerIO, error_kind, quote_ident};

const BROADCAST_CAPACITY: usize = 256;
const INITIAL_RECONNECT_DELAY_MS: u64 = 1000;
const MAX_RECONNECT_DELAY_MS: u64 = 30000;
const CLIENT_INIT_POLL_INTERVAL_MS: u64 = 100;

pub struct PostgresListener {
    senders: DashMap<String, broadcast::Sender<String>>,
    /// `None` while disconnected.
    client: tokio::sync::Mutex<Option<Client>>,
}

impl PostgresListener {
    pub fn new(connection_url: &str) -> Arc<Self> {
        let listener = Arc::new(Self {
            senders: DashMap::new(),
            client: tokio::sync::Mutex::new(None),
        });

        let driver_listener = listener.clone();
        let driver_url = connection_url.to_string();

        match tokio::runtime::Handle::try_current() {
            Ok(rt) => {
                rt.spawn(async move {
                    driver_listener.run_driver(driver_url).await;
                });
            }
            Err(_) => {
                warn!(
                    "No Tokio runtime available at PostgresListener construction; listener will not function without a running Tokio runtime"
                );
            }
        }

        listener
    }

    async fn run_driver(self: Arc<Self>, url: String) {
        let mut backoff_ms = INITIAL_RECONNECT_DELAY_MS;

        loop {
            match crate::core::postgres::make_tls_connect() {
                Ok(tls) => match tokio_postgres::connect(url.as_str(), tls).await {
                    Ok((client, connection)) => {
                        backoff_ms = INITIAL_RECONNECT_DELAY_MS;
                        self.run_connection(client, connection).await;
                    }
                    Err(e) => {
                        error!(
                            error.type = error_kind(&e),
                            "Failed to connect to PostgreSQL listener"
                        );
                    }
                },
                Err(e) => {
                    error!(
                        error = %e,
                        "Failed to create TLS config for PostgreSQL listener"
                    );
                }
            }

            backoff_ms = (backoff_ms * 2).min(MAX_RECONNECT_DELAY_MS);
            // Add +/-25% jitter to prevent thundering herd when multiple
            // listeners reconnect
            let jitter: u64 = rand::random_range(0..=backoff_ms / 4);
            let delay_ms = if rand::random_bool(0.5) {
                backoff_ms.saturating_sub(jitter)
            } else {
                backoff_ms.saturating_add(jitter)
            };
            warn!(
                delay_ms = delay_ms,
                "Reconnecting PostgreSQL listener in {delay_ms}ms"
            );
            tokio::time::sleep(Duration::from_millis(delay_ms)).await;
        }
    }

    /// Serves one connection until it is lost.
    ///
    /// A `Client` request only completes while its `Connection` is polled, so
    /// the `LISTEN` backlog has to run alongside the message loop.
    async fn run_connection<S, T>(&self, client: Client, mut connection: Connection<S, T>)
    where
        S: AsyncRead + AsyncWrite + Unpin,
        T: AsyncRead + AsyncWrite + Unpin,
    {
        // Owns `connection`: dropping it on exit fails the pending `LISTEN` of
        // a `subscribe()` call, which would otherwise keep `client` locked.
        let receive = async move {
            loop {
                match futures_util::future::poll_fn(|cx| connection.poll_message(cx)).await {
                    Some(Ok(AsyncMessage::Notification(notification))) => {
                        let channel = notification.channel().to_string();
                        let payload = notification.payload().to_string();
                        self.send_notification(&channel, payload);
                    }
                    Some(Ok(AsyncMessage::Notice(notice))) => {
                        debug!(severity = %notice.severity(), "PostgreSQL notice");
                    }
                    Some(Ok(_)) => {
                        trace!("PostgreSQL async message");
                    }
                    Some(Err(e)) => {
                        error!(
                            error.type = error_kind(&e),
                            "PostgreSQL connection lost, will reconnect"
                        );
                        break;
                    }
                    None => {
                        info!("PostgreSQL connection closed, will reconnect");
                        break;
                    }
                }
            }
        };
        let publish = async {
            self.reissue_listen_all(&client).await;
            *self.client.lock().await = Some(client);
            info!("PostgreSQL listener connection established");
        };
        tokio::join!(receive, publish);

        // Makes `subscribe()` wait for the next connection instead of using
        // the dead one.
        *self.client.lock().await = None;
    }

    async fn wait_for_client(&self, timeout: Duration) -> anyhow::Result<()> {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            if self.client.lock().await.is_some() {
                return Ok(());
            }
            if tokio::time::Instant::now() >= deadline {
                anyhow::bail!("Timeout waiting for PostgreSQL listener client to initialize");
            }
            tokio::time::sleep(Duration::from_millis(CLIENT_INIT_POLL_INTERVAL_MS)).await;
        }
    }

    async fn reissue_listen_all(&self, client: &Client) {
        // Copied because a map guard held across an await can block the
        // threads that run other tasks.
        let channels: Vec<String> = self.senders.iter().map(|e| e.key().clone()).collect();
        for channel in channels {
            let query = format!("LISTEN {}", quote_ident(&channel));
            if let Err(e) = client.batch_execute(&query).await {
                error!(
                    error.type = error_kind(&e),
                    "Failed to re-issue LISTEN after reconnection"
                );
            }
        }
    }

    fn send_notification(&self, channel: &str, payload: String) {
        if let Some(tx) = self.senders.get(channel) {
            match tx.send(payload) {
                Ok(n) => {
                    trace!(receivers = n, "Sent notification to broadcast channel");
                }
                Err(_send_err) => {
                    trace!("Notification dropped: no receivers for channel");
                }
            }
        } else {
            trace!("Notification for untracked channel, ignoring");
        }
    }
}

#[async_trait::async_trait]
impl PostgresListenerIO for PostgresListener {
    async fn subscribe(
        &self,
        channel: &str,
        payload_type: PostgresPayloadType,
    ) -> anyhow::Result<
        Pin<Box<dyn futures_util::Stream<Item = Result<ConstValue, anyhow::Error>> + Send>>,
    > {
        self.wait_for_client(Duration::from_secs(30))
            .await
            .map_err(|e| anyhow!("PostgreSQL listener not ready: {e}"))?;

        let tx = match self.senders.entry(channel.to_string()) {
            Entry::Occupied(e) => e.get().clone(),
            Entry::Vacant(e) => {
                let (tx, _) = broadcast::channel(BROADCAST_CAPACITY);
                e.insert(tx.clone());
                tx
            }
        };

        let query = format!("LISTEN {}", quote_ident(channel));
        let client_guard = self.client.lock().await;
        let client = client_guard
            .as_ref()
            .ok_or_else(|| anyhow!("PostgreSQL listener not connected"))?;
        client
            .batch_execute(&query)
            .await
            .map_err(|e| anyhow!("Failed to execute LISTEN on channel '{channel}': {e}"))?;
        drop(client_guard);

        let ch = channel.to_string();
        let rx = tx.subscribe();
        let stream = stream::unfold((rx, payload_type), move |(mut rx, payload_type)| {
            let ch = ch.clone();
            async move {
                match rx.recv().await {
                    Ok(raw_payload) => {
                        let value = match payload_type {
                            PostgresPayloadType::Json => match serde_json::from_str(&raw_payload) {
                                Ok(v) => v,
                                Err(e) => {
                                    return Some((
                                        Err(anyhow!(
                                            "Invalid NOTIFY JSON payload (channel '{ch}'): {e}"
                                        )),
                                        (rx, payload_type),
                                    ));
                                }
                            },
                            PostgresPayloadType::Text => ConstValue::String(raw_payload),
                        };
                        Some((Ok(value), (rx, payload_type)))
                    }
                    Err(broadcast::error::RecvError::Closed) => None,
                    Err(broadcast::error::RecvError::Lagged(n)) => Some((
                        Err(anyhow!(
                            "Broadcast channel lagged (channel '{ch}'): skipped {n} messages"
                        )),
                        (rx, payload_type),
                    )),
                }
            }
        });

        Ok(Box::pin(stream))
    }
}

#[cfg(test)]
mod tests {
    #![expect(clippy::unwrap_used, reason = "test code")]
    use futures_util::StreamExt;
    use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream};
    use tokio::task::JoinHandle;
    use tokio::time::timeout;
    use tokio_postgres::NoTls;

    use super::*;

    /// Time is paused in these tests, so a deadlock hits this at once.
    const DEADLOCK: Duration = Duration::from_secs(60);

    /// The server end of a connection, speaking just enough of the wire
    /// protocol to answer `LISTEN`.
    struct FakeServer(DuplexStream);

    impl FakeServer {
        async fn read_body(&mut self) -> Vec<u8> {
            let len = self.0.read_u32().await.unwrap();
            let mut body = vec![0; len as usize - 4];
            self.0.read_exact(&mut body).await.unwrap();
            body
        }

        async fn send(&mut self, tag: u8, body: &[u8]) {
            let len = u32::try_from(body.len() + 4).unwrap();
            self.0.write_u8(tag).await.unwrap();
            self.0.write_u32(len).await.unwrap();
            self.0.write_all(body).await.unwrap();
        }

        async fn expect_query(&mut self, query: &str) {
            assert_eq!(self.0.read_u8().await.unwrap(), b'Q');
            let body = self.read_body().await;
            assert_eq!(String::from_utf8(body).unwrap(), format!("{query}\0"));
        }

        async fn accept_listen(&mut self, channel: &str) {
            self.expect_query(&format!("LISTEN \"{channel}\"")).await;
            self.send(b'C', b"LISTEN\0").await;
            self.send(b'Z', b"I").await;
        }

        async fn notify(&mut self, channel: &str, payload: &str) {
            let mut body = 1_u32.to_be_bytes().to_vec();
            body.extend_from_slice(format!("{channel}\0{payload}\0").as_bytes());
            self.send(b'A', &body).await;
        }
    }

    fn disconnected_listener() -> Arc<PostgresListener> {
        Arc::new(PostgresListener {
            senders: DashMap::new(),
            client: tokio::sync::Mutex::new(None),
        })
    }

    /// Connects `listener` to a new server, as `run_driver()` does. The task
    /// ends once the connection is lost.
    async fn connect(listener: &Arc<PostgresListener>) -> (FakeServer, JoinHandle<()>) {
        let (client_io, server_io) = tokio::io::duplex(1024);
        let mut server = FakeServer(server_io);
        let mut config = tokio_postgres::Config::new();
        config.user("test");
        let (connected, ()) = tokio::join!(config.connect_raw(client_io, NoTls), async {
            server.read_body().await;
            server.send(b'R', &0_u32.to_be_bytes()).await;
            server.send(b'Z', b"I").await;
        });
        let (client, connection) = connected.unwrap();
        let listener = listener.clone();
        let task = tokio::spawn(async move { listener.run_connection(client, connection).await });
        (server, task)
    }

    #[tokio::test(start_paused = true)]
    async fn reconnect_restores_subscriptions() {
        let listener = disconnected_listener();
        let (mut server, connection) = connect(&listener).await;
        let (stream, ()) = tokio::join!(
            listener.subscribe("first", PostgresPayloadType::Text),
            server.accept_listen("first"),
        );
        let mut stream = stream.unwrap();

        drop(server);
        timeout(DEADLOCK, connection).await.unwrap().unwrap();
        let (mut server, _connection) = connect(&listener).await;
        timeout(DEADLOCK, server.accept_listen("first"))
            .await
            .unwrap();

        server.notify("first", "hello").await;
        let received = timeout(DEADLOCK, stream.next()).await.unwrap();
        assert_eq!(
            received.unwrap().unwrap(),
            ConstValue::String("hello".to_string())
        );
        let (second, ()) = timeout(DEADLOCK, async {
            tokio::join!(
                listener.subscribe("second", PostgresPayloadType::Text),
                server.accept_listen("second"),
            )
        })
        .await
        .unwrap();
        assert!(second.is_ok());
    }

    #[tokio::test(start_paused = true)]
    async fn losing_the_connection_fails_a_pending_subscribe() {
        let listener = disconnected_listener();
        let (mut server, connection) = connect(&listener).await;

        let (pending, ()) = timeout(DEADLOCK, async {
            tokio::join!(
                listener.subscribe("channel", PostgresPayloadType::Text),
                async move {
                    server.expect_query("LISTEN \"channel\"").await;
                    drop(server);
                },
            )
        })
        .await
        .unwrap();

        assert!(pending.is_err());
        timeout(DEADLOCK, connection).await.unwrap().unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn subscribe_waits_for_the_next_connection() {
        let listener = disconnected_listener();
        let (server, connection) = connect(&listener).await;
        drop(server);
        timeout(DEADLOCK, connection).await.unwrap().unwrap();

        let (subscribed, _server) = timeout(DEADLOCK, async {
            tokio::join!(
                listener.subscribe("channel", PostgresPayloadType::Text),
                async {
                    let (mut server, _) = connect(&listener).await;
                    server.accept_listen("channel").await;
                    server
                },
            )
        })
        .await
        .unwrap();

        assert!(subscribed.is_ok());
    }
}
