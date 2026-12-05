//! Regression for audit finding #35: aborted tasks that do not stop still count, cannot emit a
//! stale message for a reused id, and cannot emit after `serve` returns.

#![cfg(feature = "ws")]

use std::{
    sync::{Arc, Mutex, mpsc as std_mpsc},
    time::{Duration, Instant},
};

use futures::stream;
use gql::{Field, ObjectType, Schema, TypeRef, Value};
use serde_json::{Value as JsonValue, json};
use suku::{
    Context, Server,
    ws::{self, WsConfig, WsInput, WsOutput},
};
use tokio::{sync::mpsc, task::JoinHandle};

/// A schema whose `blocked` field blocks the polling thread on a std channel. Abort cannot stop
/// it until `release` is sent, which is exactly the "abort is only a request" case under test.
struct Blocker {
    started: mpsc::UnboundedSender<&'static str>,
    resumed: mpsc::UnboundedSender<&'static str>,
    receiver: Arc<Mutex<std_mpsc::Receiver<()>>>,
}

fn schema(blocker: Blocker) -> Schema {
    let Blocker {
        started,
        resumed,
        receiver,
    } = blocker;

    let blocked = Field::new("blocked", TypeRef::string().non_null()).resolve({
        let started = started.clone();
        let resumed = resumed.clone();
        let receiver = Arc::clone(&receiver);
        move |_| {
            let started = started.clone();
            let resumed = resumed.clone();
            let receiver = Arc::clone(&receiver);
            Box::pin(async move {
                let _ = started.send("blocked");
                // Blocking `recv` inside the poll: the task cannot observe the abort until it
                // returns, so it lingers and must keep counting against `max_operations`.
                let guard = receiver.lock().unwrap_or_else(|error| error.into_inner());
                let _ = guard.recv();
                drop(guard);
                let _ = resumed.send("blocked");
                Ok(Value::from("blocked-payload"))
            })
        }
    });

    let hello = Field::new("hello", TypeRef::string().non_null())
        .resolve(|_| Box::pin(async { Ok(Value::from("world")) }));

    let query = ObjectType::new("Query").field(blocked).field(hello);
    let mut builder = Schema::builder();
    builder.add_type(query.into());
    builder.query("Query").build().expect("valid schema")
}

fn subscribe(id: &str, query: &str) -> JsonValue {
    json!({"id": id, "type": "subscribe", "payload": {"query": query}})
}

fn init() -> JsonValue {
    json!({"type": "connection_init"})
}

fn complete(id: &str) -> JsonValue {
    json!({"id": id, "type": "complete"})
}

async fn recv_output(receiver: &mut mpsc::Receiver<WsOutput>) -> WsOutput {
    tokio::time::timeout(Duration::from_secs(2), receiver.recv())
        .await
        .expect("timed out waiting for WebSocket output")
        .expect("WebSocket output channel closed")
}

async fn recv_json(receiver: &mut mpsc::Receiver<WsOutput>) -> JsonValue {
    match recv_output(receiver).await {
        WsOutput::Text(text) => serde_json::from_str(&text).expect("protocol JSON"),
        WsOutput::Close { code, reason } => panic!("unexpected close {code}: {reason}"),
    }
}

async fn wait_signal(receiver: &mut mpsc::UnboundedReceiver<&'static str>, expected: &'static str) {
    let actual = tokio::time::timeout(Duration::from_secs(2), receiver.recv())
        .await
        .expect("timed out waiting for the resolver")
        .expect("resolver notification closed");
    assert_eq!(actual, expected);
}

struct Harness {
    input: mpsc::UnboundedSender<WsInput>,
    output: mpsc::Receiver<WsOutput>,
    connection: JoinHandle<()>,
    started: mpsc::UnboundedReceiver<&'static str>,
    resumed: mpsc::UnboundedReceiver<&'static str>,
    release: std_mpsc::Sender<()>,
}

impl Harness {
    fn start(config: WsConfig) -> Self {
        let (started_tx, started) = mpsc::unbounded_channel();
        let (resumed_tx, resumed) = mpsc::unbounded_channel();
        let (release, receiver) = std_mpsc::channel();
        let server = Server::new(schema(Blocker {
            started: started_tx,
            resumed: resumed_tx,
            receiver: Arc::new(Mutex::new(receiver)),
        }));

        let (input, mut input_rx) = mpsc::unbounded_channel::<WsInput>();
        let incoming = stream::poll_fn(move |context| input_rx.poll_recv(context));
        let (outgoing, output) = mpsc::channel(64);
        let connection = tokio::spawn(ws::serve(
            server,
            config,
            Context::empty(),
            incoming,
            outgoing,
        ));

        Self {
            input,
            output,
            connection,
            started,
            resumed,
            release,
        }
    }

    async fn ready(config: WsConfig) -> Self {
        let mut harness = Self::start(config);
        harness.send(init());
        assert_eq!(
            recv_json(&mut harness.output).await["type"],
            "connection_ack"
        );
        harness
    }

    fn send(&self, message: JsonValue) {
        self.input
            .send(WsInput::Text(message.to_string()))
            .expect("send message");
    }

    async fn subscribe_blocked(&mut self, id: &str) {
        self.send(subscribe(id, "{ blocked }"));
        wait_signal(&mut self.started, "blocked").await;
    }

    fn release(&self) {
        self.release.send(()).expect("release resolver");
    }
}

/// A blocked task that was completed by the client still holds its `max_operations` slot.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cap_counts_aborted_blocked_task() {
    let mut harness = Harness::ready(WsConfig::default().max_operations(1)).await;

    harness.subscribe_blocked("a").await;
    harness.send(complete("a"));
    harness.send(subscribe("b", "{ hello }"));

    let rejected = recv_json(&mut harness.output).await;
    assert_eq!(rejected["id"], "b");
    assert_eq!(rejected["type"], "error", "{rejected}");
    assert!(
        rejected["payload"]
            .as_array()
            .is_some_and(|errors| !errors.is_empty())
    );

    harness.release();

    // Once the blocked task actually unwinds its slot can be reused; probes cover the gap between
    // the release and the task finishing.
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut attempt = 0;
    loop {
        assert!(
            Instant::now() < deadline,
            "the freed slot was never admitted"
        );
        let id = format!("probe{attempt}");
        harness.send(subscribe(&id, "{ hello }"));
        let message = recv_json(&mut harness.output).await;
        if message["id"] == id.as_str() && message["type"] == "next" {
            assert_eq!(message["payload"]["data"]["hello"], "world");
            break;
        }
        assert_eq!(
            message["type"], "error",
            "expected an error while the blocked task still counts, got {message}"
        );
        attempt += 1;
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    harness.connection.abort();
}

/// Releasing a completed task must not deliver its `next` under an id now owned by a successor.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_stale_next_after_id_reuse() {
    let mut harness = Harness::ready(WsConfig::default().max_operations(0)).await;

    harness.subscribe_blocked("x").await;
    harness.send(complete("x"));
    harness.send(subscribe("x", "{ hello }"));

    let next = recv_json(&mut harness.output).await;
    assert_eq!(next["id"], "x");
    assert_eq!(next["type"], "next");
    assert_eq!(next["payload"]["data"]["hello"], "world");
    let done = recv_json(&mut harness.output).await;
    assert_eq!(done["id"], "x");
    assert_eq!(done["type"], "complete");

    harness.release();
    // Wait for the resolver to return, then let its task attempt (and reject) the stale send
    // before probing the connection.
    wait_signal(&mut harness.resumed, "blocked").await;
    tokio::time::sleep(Duration::from_millis(100)).await;

    harness.send(json!({"type": "ping", "payload": {"n": 35}}));
    loop {
        let message = recv_json(&mut harness.output).await;
        if message["type"] == "pong" {
            assert_eq!(message["payload"]["n"], 35);
            break;
        }
        if message["id"] == "x" {
            assert_ne!(
                message["type"], "complete",
                "an aborted task emitted a second complete for a reused id"
            );
            assert!(
                message["payload"]["data"].get("blocked").is_none(),
                "an aborted task delivered stale data for a reused id: {message}"
            );
        }
    }

    // Nothing else may be queued behind the pong.
    tokio::time::sleep(Duration::from_millis(100)).await;
    while let Ok(output) = harness.output.try_recv() {
        if let WsOutput::Text(text) = output {
            let message: JsonValue = serde_json::from_str(&text).expect("protocol JSON");
            assert!(
                message["id"] != "x" || message["type"] != "next",
                "stale next after the connection was drained: {message}"
            );
            assert!(
                message["id"] != "x" || message["type"] != "complete",
                "stale complete after the connection was drained: {message}"
            );
        }
    }

    harness.connection.abort();
}

/// Shutdown waits for the blocked task to observe the release, and emits nothing after returning.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn nothing_emitted_after_serve_returns() {
    let mut harness = Harness::ready(WsConfig::default().max_operations(0)).await;

    harness.subscribe_blocked("x").await;
    let Harness {
        input,
        mut output,
        connection,
        release,
        ..
    } = harness;
    drop(input);

    let release_thread = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(100));
        release.send(()).expect("release resolver");
    });

    let started = Instant::now();
    tokio::time::timeout(Duration::from_secs(3), connection)
        .await
        .expect("serve did not return after the task unwound")
        .expect("serve panicked");
    let elapsed = started.elapsed();
    assert!(
        elapsed >= Duration::from_millis(90),
        "serve returned before the blocked task was released: {elapsed:?}"
    );
    release_thread.join().expect("release thread panicked");

    // All senders are gone now: a Text frame here would be an emission after `serve` returned.
    match tokio::time::timeout(Duration::from_millis(500), output.recv()).await {
        Err(_) | Ok(None) | Ok(Some(WsOutput::Close { .. })) => {}
        Ok(Some(WsOutput::Text(text))) => {
            panic!("message emitted after serve returned: {text}")
        }
    }
}

/// A task that never stops must not stop shutdown forever; nothing may be emitted afterwards.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn disconnect_join_is_bounded() {
    let mut harness = Harness::ready(WsConfig::default().max_operations(0)).await;

    harness.subscribe_blocked("x").await;
    let Harness {
        input,
        mut output,
        connection,
        release,
        ..
    } = harness;
    drop(input);

    let started = Instant::now();
    tokio::time::timeout(Duration::from_secs(2), connection)
        .await
        .expect("shutdown join exceeded SHUTDOWN_JOIN_TIMEOUT + 1 s")
        .expect("serve panicked");
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "serve did not return within the bounded shutdown"
    );

    match tokio::time::timeout(Duration::from_millis(200), output.recv()).await {
        Err(_) | Ok(None) | Ok(Some(WsOutput::Close { .. })) => {}
        Ok(Some(WsOutput::Text(text))) => {
            panic!("message emitted while the blocked task was still running: {text}")
        }
    }

    // Let the detached task unwind at the end of the test; `closed` must keep it silent.
    release.send(()).expect("release resolver");
    tokio::time::sleep(Duration::from_millis(200)).await;
    while let Ok(output) = output.try_recv() {
        assert!(
            !matches!(output, WsOutput::Text(_)),
            "message emitted after shutdown: {output:?}"
        );
    }
}
