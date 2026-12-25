//! Replays traces generated from `specs/redis_listener.qnt` against the
//! listener. Requires the `quint` CLI on `PATH`.

use std::collections::{BTreeMap, VecDeque};

use anyhow::{Context, ensure};
use futures_util::FutureExt;
use quint_connect::{Driver, Result, State, Step, quint_run, switch};
use serde::Deserialize;
use tokio::runtime::{Builder, Runtime};
use tokio::sync::{Semaphore, broadcast};

use super::tests::FakeSink;
use super::{RedisListener, Subscription};

const CHANNEL: &str = "channel";

struct ListenerDriver {
    listener: RedisListener,
    server: FakeSink,
    /// Every `Sender` seen so far; the spec numbers them from 1 in this order.
    known_senders: Vec<broadcast::Sender<String>>,
    sender_of: BTreeMap<i64, i64>,
    subscriptions: BTreeMap<i64, Subscription>,
    /// One idle runtime per spawned `UNSUBSCRIBE` task, so that the trace
    /// decides when each of them runs.
    unsubscribes: VecDeque<Runtime>,
}

impl Default for ListenerDriver {
    fn default() -> Self {
        let server = FakeSink::new(Semaphore::MAX_PERMITS);
        Self {
            listener: RedisListener::new_for_test(Some(Box::new(server.clone()))),
            server,
            known_senders: Vec::new(),
            sender_of: (1..=3).map(|s| (s, 0)).collect(),
            subscriptions: BTreeMap::new(),
            unsubscribes: VecDeque::new(),
        }
    }
}

impl ListenerDriver {
    /// The number of the `Sender` in the map, 0 without an entry.
    fn entry(&self) -> Result<i64> {
        let Some(tx) = self.listener.senders.get(CHANNEL) else {
            return Ok(0);
        };
        let index = self
            .known_senders
            .iter()
            .position(|s| s.same_channel(&tx))
            .context("the map holds an unknown Sender")?;
        Ok(i64::try_from(index + 1)?)
    }

    fn register(&mut self, s: i64) -> Result {
        let subscription = self.listener.register_subscriber(CHANNEL);
        self.subscriptions.insert(s, subscription);
        if self.entry().is_err() {
            let tx = self.listener.senders.get(CHANNEL);
            self.known_senders.extend(tx.map(|tx| tx.clone()));
        }
        self.sender_of.insert(s, self.entry()?);
        Ok(())
    }

    fn issue_subscribe(&self) -> Result {
        self.listener
            .issue_subscribe(CHANNEL)
            .now_or_never()
            .context("SUBSCRIBE did not complete")?
    }

    fn disconnect(&mut self, s: i64) -> Result {
        let runtime = Builder::new_current_thread().build()?;
        {
            let _entered = runtime.enter();
            drop(self.subscriptions.remove(&s));
        }
        if runtime.metrics().num_alive_tasks() > 0 {
            self.unsubscribes.push_back(runtime);
        }
        Ok(())
    }

    fn run_unsubscribe(&mut self) -> Result {
        let runtime = self
            .unsubscribes
            .pop_front()
            .context("no UNSUBSCRIBE is pending")?;
        runtime.block_on(tokio::task::yield_now());
        ensure!(
            runtime.metrics().num_alive_tasks() == 0,
            "UNSUBSCRIBE did not complete"
        );
        Ok(())
    }
}

#[derive(Debug, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ListenerState {
    entry: i64,
    sender_of: BTreeMap<i64, i64>,
    server_sub: bool,
    pending_unsub: usize,
}

impl State<ListenerDriver> for ListenerState {
    fn from_driver(driver: &ListenerDriver) -> Result<Self> {
        Ok(Self {
            entry: driver.entry()?,
            sender_of: driver.sender_of.clone(),
            server_sub: driver.server.is_subscribed(CHANNEL),
            pending_unsub: driver.unsubscribes.len(),
        })
    }
}

impl Driver for ListenerDriver {
    type State = ListenerState;

    fn step(&mut self, step: &Step) -> Result {
        switch!(step {
            init => *self = Self::default(),
            register(s) => self.register(s)?,
            issueSubscribe => self.issue_subscribe()?,
            disconnect(s) => self.disconnect(s)?,
            runUnsubscribe => self.run_unsubscribe()?,
        })
    }
}

#[quint_run(spec = "specs/redis_listener.qnt", max_samples = 1000)]
fn listener_follows_spec() -> impl Driver {
    ListenerDriver::default()
}
