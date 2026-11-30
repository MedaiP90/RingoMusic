// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 RingoMusic contributors

use std::fs;
use std::io;
use std::path::PathBuf;
use std::process;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::sync::broadcast;
use tokio::task::{AbortHandle, JoinHandle};
use tokio::time;

use super::{ChildProcess, Launcher};
use crate::protocol::{ErrorCode, PROTOCOL_VERSION};
use ringo_am_api::{ApiTransport, TransportError, WriteMethod, WriteRequest};

use crate::{EngineConfig, EngineEvent, Error, PlaybackEngine, SidecarEngine, SidecarTransport};

const EVENT_TIMEOUT: Duration = Duration::from_secs(10);

/// Directory for the socket of one test. Removed on drop.
struct TestDir(PathBuf);

impl TestDir {
    fn new(name: &str) -> Self {
        Self(std::env::temp_dir().join(format!("ringo-{name}-{}", process::id())))
    }

    fn config(&self) -> EngineConfig {
        EngineConfig {
            command: PathBuf::from("unused"),
            args: Vec::new(),
            socket_path: self.0.join("ringomusic/engine.sock"),
            data_dir: self.0.join("data"),
        }
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Protocol version that the client does not support.
const WRONG_PROTOCOL: u32 = 99;

/// How the fake engine behaves.
#[derive(Clone, Copy)]
enum Behavior {
    /// Connects, sends `engine.ready`, and answers requests.
    Serve,
    /// Never connects.
    Silent,
    /// Exits at once, like an engine that crashes at start.
    Exit,
    /// Exits at once and reports a sandbox failure.
    SandboxFailure,
    /// Connects and sends `engine.incompatible` instead of `engine.ready`.
    Incompatible,
    /// Connects and sends `engine.hello` with another protocol version.
    WrongProtocol,
}

/// Launcher that runs a fake engine as a task in the test process.
#[derive(Clone)]
struct FakeLauncher {
    behavior: Behavior,
    launches: Arc<AtomicUsize>,
    /// Number of `api.write` requests that the fake engines received.
    writes: Arc<AtomicUsize>,
    tasks: Arc<Mutex<Vec<AbortHandle>>>,
}

impl FakeLauncher {
    fn new(behavior: Behavior) -> Self {
        Self {
            behavior,
            launches: Arc::default(),
            writes: Arc::default(),
            tasks: Arc::default(),
        }
    }

    fn launch_count(&self) -> usize {
        self.launches.load(Ordering::SeqCst)
    }

    fn write_count(&self) -> usize {
        self.writes.load(Ordering::SeqCst)
    }

    /// Stops the newest fake engine, like a crash.
    fn crash_latest(&self) {
        let tasks = self.tasks.lock().expect("task list is not poisoned");
        tasks.last().expect("a fake engine was started").abort();
    }
}

impl Launcher for FakeLauncher {
    type Process = FakeProcess;

    fn launch(&self, config: &EngineConfig) -> io::Result<FakeProcess> {
        self.launches.fetch_add(1, Ordering::SeqCst);
        let socket_path = config.socket_path.clone();
        let behavior = self.behavior;
        let writes = Arc::clone(&self.writes);
        let task = tokio::spawn(async move {
            match behavior {
                Behavior::Serve => serve(&socket_path, &writes).await,
                Behavior::Incompatible => report_incompatible(&socket_path).await,
                Behavior::WrongProtocol => report_wrong_protocol(&socket_path).await,
                Behavior::Silent => std::future::pending().await,
                Behavior::Exit | Behavior::SandboxFailure => {}
            }
        });
        self.tasks
            .lock()
            .expect("task list is not poisoned")
            .push(task.abort_handle());
        Ok(FakeProcess {
            task,
            sandbox_failed: matches!(behavior, Behavior::SandboxFailure),
        })
    }
}

struct FakeProcess {
    task: JoinHandle<()>,
    sandbox_failed: bool,
}

impl ChildProcess for FakeProcess {
    async fn wait(&mut self) {
        let _ = (&mut self.task).await;
    }

    async fn kill(&mut self) {
        self.task.abort();
    }

    fn sandbox_failed(&self) -> bool {
        self.sandbox_failed
    }
}

/// The engine side of the protocol, in short form. Counts the `api.write` requests
/// in `write_count`.
async fn serve(socket_path: &std::path::Path, write_count: &AtomicUsize) {
    let stream = UnixStream::connect(socket_path)
        .await
        .expect("fake engine connects");
    let (read_half, mut writer) = stream.into_split();
    let mut lines = BufReader::new(read_half).lines();
    send(&mut writer, &hello()).await;
    send(
        &mut writer,
        &json!({"jsonrpc": "2.0", "method": "engine.ready"}),
    )
    .await;

    while let Ok(Some(line)) = lines.next_line().await {
        let request: Value = serde_json::from_str(&line).expect("client sends valid JSON");
        let reply = if request["method"] == "auth.status" {
            json!({"result": {"authorized": true, "storefront": "us"}})
        } else if request["method"] == "api.write" {
            write_count.fetch_add(1, Ordering::SeqCst);
            write_reply(&request["params"])
        } else {
            json!({"result": null})
        };
        let mut message = json!({"jsonrpc": "2.0", "id": request["id"]});
        message
            .as_object_mut()
            .expect("message is an object")
            .extend(reply.as_object().expect("reply is an object").clone());
        send(&mut writer, &message).await;
        if request["method"] == "engine.shutdown" {
            return;
        }
    }
}

/// Answers `api.write`: the path decides the reply.
fn write_reply(params: &Value) -> Value {
    match params["path"].as_str() {
        Some("/v1/me/library/playlists") => {
            json!({"error": {"code": -32001, "message": "not authorized"}})
        }
        Some("/v1/me/favorites") => json!({"result": null}),
        _ => json!({"result": {"echo": params}}),
    }
}

/// Sends `engine.incompatible` and keeps the connection open.
async fn report_incompatible(socket_path: &std::path::Path) {
    let stream = UnixStream::connect(socket_path)
        .await
        .expect("fake engine connects");
    let (_read_half, mut writer) = stream.into_split();
    send(&mut writer, &hello()).await;
    send(
        &mut writer,
        &json!({
            "jsonrpc": "2.0",
            "method": "engine.incompatible",
            "params": { "check": "player", "detail": "missing" }
        }),
    )
    .await;
    std::future::pending::<()>().await;
}

/// Sends an `engine.hello` with a wrong protocol version and keeps the connection open.
async fn report_wrong_protocol(socket_path: &std::path::Path) {
    let stream = UnixStream::connect(socket_path)
        .await
        .expect("fake engine connects");
    let (_read_half, mut writer) = stream.into_split();
    send(&mut writer, &hello_with_protocol(WRONG_PROTOCOL)).await;
    std::future::pending::<()>().await;
}

fn hello() -> Value {
    hello_with_protocol(PROTOCOL_VERSION)
}

fn hello_with_protocol(proto: u32) -> Value {
    json!({
        "jsonrpc": "2.0",
        "method": "engine.hello",
        "params": { "proto": proto, "engine_version": "0.1.0", "electron": "41.0.0" }
    })
}

async fn send(writer: &mut tokio::net::unix::OwnedWriteHalf, message: &Value) {
    let line = format!("{message}\n");
    writer
        .write_all(line.as_bytes())
        .await
        .expect("fake engine writes");
}

async fn next_event(events: &mut broadcast::Receiver<EngineEvent>) -> EngineEvent {
    time::timeout(EVENT_TIMEOUT, events.recv())
        .await
        .expect("an event arrives in time")
        .expect("the event channel stays open")
}

#[tokio::test]
async fn call_before_ready_returns_not_ready() {
    let dir = TestDir::new("not-ready");
    let engine = SidecarEngine::start_with(FakeLauncher::new(Behavior::Silent), dir.config())
        .expect("engine starts");

    assert!(matches!(engine.play().await, Err(Error::NotReady)));
    engine.shutdown().await.expect("shutdown works");
}

#[tokio::test]
async fn engine_restarts_after_it_exits() {
    let dir = TestDir::new("restart");
    let launcher = FakeLauncher::new(Behavior::Serve);
    let engine = SidecarEngine::start_with(launcher.clone(), dir.config()).expect("engine starts");
    let mut events = engine.events();

    assert_eq!(next_event(&mut events).await, EngineEvent::Ready);
    assert!(engine.auth_status().await.expect("status works").authorized);

    launcher.crash_latest();

    assert_eq!(next_event(&mut events).await, EngineEvent::Restarted);
    assert_eq!(next_event(&mut events).await, EngineEvent::Ready);
    assert_eq!(launcher.launch_count(), 2);
    assert!(engine.auth_status().await.expect("status works").authorized);
    engine.shutdown().await.expect("shutdown works");
}

#[tokio::test]
async fn shutdown_stops_the_engine_without_restart() {
    let dir = TestDir::new("shutdown");
    let launcher = FakeLauncher::new(Behavior::Serve);
    let engine = SidecarEngine::start_with(launcher.clone(), dir.config()).expect("engine starts");
    let mut events = engine.events();
    assert_eq!(next_event(&mut events).await, EngineEvent::Ready);

    engine.shutdown().await.expect("shutdown works");

    assert_eq!(launcher.launch_count(), 1);
    assert!(matches!(engine.play().await, Err(Error::NotReady)));
}

/// Time that a test waits for the supervisor to give up. It includes the
/// delays between the restarts.
const GIVE_UP_TIMEOUT: Duration = Duration::from_secs(120);

async fn wait_for_give_up(events: &mut broadcast::Receiver<EngineEvent>) {
    let wait = async {
        while events.recv().await.expect("the event channel stays open") != EngineEvent::GaveUp {}
    };
    time::timeout(GIVE_UP_TIMEOUT, wait)
        .await
        .expect("the supervisor gives up in time");
}

#[tokio::test(start_paused = true)]
async fn restart_after_give_up_allows_new_attempts() {
    let dir = TestDir::new("give-up");
    let launcher = FakeLauncher::new(Behavior::Exit);
    let engine = SidecarEngine::start_with(launcher.clone(), dir.config()).expect("engine starts");
    let mut events = engine.events();
    wait_for_give_up(&mut events).await;
    // One start and five restarts.
    assert_eq!(launcher.launch_count(), 6);

    engine.restart().await.expect("restart request is accepted");

    wait_for_give_up(&mut events).await;
    assert_eq!(launcher.launch_count(), 12);
    engine.shutdown().await.expect("shutdown works");
}

#[tokio::test(start_paused = true)]
async fn sandbox_failure_is_reported_without_restart() {
    let dir = TestDir::new("sandbox");
    let launcher = FakeLauncher::new(Behavior::SandboxFailure);
    let engine = SidecarEngine::start_with(launcher.clone(), dir.config()).expect("engine starts");
    let mut events = engine.events();

    let event = next_event(&mut events).await;
    assert!(matches!(
        event,
        EngineEvent::Error {
            code: ErrorCode::SandboxFailed,
            fatal: true,
            ..
        }
    ));
    time::sleep(Duration::from_secs(120)).await;
    assert_eq!(launcher.launch_count(), 1);

    engine.restart().await.expect("restart request is accepted");
    let event = next_event(&mut events).await;
    assert!(matches!(event, EngineEvent::Error { .. }));
    assert_eq!(launcher.launch_count(), 2);
    engine.shutdown().await.expect("shutdown works");
}

#[tokio::test(start_paused = true)]
async fn incompatible_engine_is_not_restarted_until_requested() {
    let dir = TestDir::new("incompatible");
    let launcher = FakeLauncher::new(Behavior::Incompatible);
    let engine = SidecarEngine::start_with(launcher.clone(), dir.config()).expect("engine starts");
    let mut events = engine.events();

    let event = next_event(&mut events).await;
    assert!(matches!(event, EngineEvent::Incompatible { .. }));
    time::sleep(Duration::from_secs(120)).await;
    assert_eq!(launcher.launch_count(), 1);

    engine.restart().await.expect("restart request is accepted");
    let event = next_event(&mut events).await;
    assert!(matches!(event, EngineEvent::Incompatible { .. }));
    assert_eq!(launcher.launch_count(), 2);
    engine.shutdown().await.expect("shutdown works");
}

#[tokio::test(start_paused = true)]
async fn protocol_mismatch_is_not_restarted_until_requested() {
    let dir = TestDir::new("protocol-mismatch");
    let launcher = FakeLauncher::new(Behavior::WrongProtocol);
    let engine = SidecarEngine::start_with(launcher.clone(), dir.config()).expect("engine starts");
    let mut events = engine.events();

    let event = next_event(&mut events).await;
    assert_eq!(
        event,
        EngineEvent::ProtocolMismatch {
            expected: PROTOCOL_VERSION,
            actual: WRONG_PROTOCOL
        }
    );
    time::sleep(Duration::from_secs(120)).await;
    assert_eq!(launcher.launch_count(), 1);

    engine.restart().await.expect("restart request is accepted");
    let event = next_event(&mut events).await;
    assert!(matches!(event, EngineEvent::ProtocolMismatch { .. }));
    assert_eq!(launcher.launch_count(), 2);
    engine.shutdown().await.expect("shutdown works");
}

/// Starts a fake engine and returns a transport that is ready to use, with the
/// launcher that counts the requests.
async fn ready_transport(
    name: &str,
) -> (TestDir, Arc<SidecarEngine>, SidecarTransport, FakeLauncher) {
    let dir = TestDir::new(name);
    let launcher = FakeLauncher::new(Behavior::Serve);
    let engine =
        Arc::new(SidecarEngine::start_with(launcher.clone(), dir.config()).expect("engine starts"));
    let mut events = engine.events();
    assert_eq!(next_event(&mut events).await, EngineEvent::Ready);
    let transport = SidecarTransport::new(Arc::clone(&engine));
    (dir, engine, transport, launcher)
}

fn post(path: &str) -> WriteRequest<'_> {
    WriteRequest {
        method: WriteMethod::Post,
        path,
        query: &[("l", "en")],
        body: None,
    }
}

#[tokio::test]
async fn transport_write_returns_the_response() {
    let (_dir, engine, transport, _launcher) = ready_transport("write-ok").await;

    let response = transport.write(post("/v1/me/library")).await;

    let echo = response.expect("write works").expect("response has a body");
    assert_eq!(echo["echo"]["method"], "POST");
    assert_eq!(echo["echo"]["path"], "/v1/me/library");
    assert_eq!(echo["echo"]["query"]["l"], "en");
    engine.shutdown().await.expect("shutdown works");
}

#[tokio::test]
async fn transport_write_returns_none_for_an_empty_response() {
    let (_dir, engine, transport, _launcher) = ready_transport("write-empty").await;

    let response = transport.write(post("/v1/me/favorites")).await;

    assert_eq!(response.expect("write works"), None);
    engine.shutdown().await.expect("shutdown works");
}

#[tokio::test]
async fn transport_write_maps_an_engine_error() {
    let (_dir, engine, transport, _launcher) = ready_transport("write-error").await;

    let response = transport.write(post("/v1/me/library/playlists")).await;

    assert!(matches!(
        response,
        Err(ringo_am_api::Error::Transport(
            TransportError::NotAuthorized
        ))
    ));
    engine.shutdown().await.expect("shutdown works");
}

#[tokio::test]
async fn transport_write_rejects_a_path_outside_me_without_a_request() {
    let (_dir, engine, transport, launcher) = ready_transport("write-invalid").await;
    let path = "/v1/catalog/us/songs";
    let expected = crate::protocol::ApiWriteRequest {
        method: crate::protocol::WriteMethod::Post,
        path: path.to_owned(),
        query: std::collections::BTreeMap::new(),
        body: None,
    }
    .validate()
    .expect_err("path is outside the patterns")
    .to_string();

    let response = transport.write(post(path)).await;

    match response {
        Err(ringo_am_api::Error::Transport(TransportError::Other { message })) => {
            assert_eq!(message, expected);
        }
        other => panic!("expected the validate() error, got {other:?}"),
    }
    assert_eq!(launcher.write_count(), 0);
    // A permitted write reaches the fake engine, so the counter works.
    transport
        .write(post("/v1/me/library"))
        .await
        .expect("write works");
    assert_eq!(launcher.write_count(), 1);
    engine.shutdown().await.expect("shutdown works");
}
