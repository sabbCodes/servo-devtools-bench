use std::cell::Cell;
use std::env;
use std::fs;
use std::io::{Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::process::Command;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use dpi::PhysicalSize;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use servo::profile_traits::mem::MemoryReportResult;
use servo::{
    AllowOrDenyRequest, EventLoopWaker, LoadStatus, Preferences, RenderingContext, Servo,
    ServoBuilder, ServoDelegate, SoftwareRenderingContext, WebView, WebViewBuilder,
    WebViewDelegate,
};
use servo_allocator as _;
use servo_base::generic_channel::GenericCallback;
use url::Url;

const RESULT_PREFIX: &str = "__BENCH_RESULT__:";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Scenario {
    Navigation,
    Console,
    Network,
    DomMutations,
}

impl Scenario {
    fn all() -> &'static [Scenario] {
        &[
            Scenario::Navigation,
            Scenario::Console,
            Scenario::Network,
            Scenario::DomMutations,
        ]
    }

    fn as_str(&self) -> &'static str {
        match self {
            Scenario::Navigation => "navigation",
            Scenario::Console => "console",
            Scenario::Network => "network",
            Scenario::DomMutations => "dom-mutations",
        }
    }

    fn from_str(s: &str) -> Option<Self> {
        match s {
            "navigation" => Some(Scenario::Navigation),
            "console" => Some(Scenario::Console),
            "network" => Some(Scenario::Network),
            "dom-mutations" => Some(Scenario::DomMutations),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
    Disabled,
    Disconnected,
    Connected,
}

impl Mode {
    fn all() -> &'static [Mode] {
        &[Mode::Disabled, Mode::Disconnected, Mode::Connected]
    }

    fn as_str(&self) -> &'static str {
        match self {
            Mode::Disabled => "disabled",
            Mode::Disconnected => "disconnected",
            Mode::Connected => "connected",
        }
    }

    fn from_str(s: &str) -> Option<Self> {
        match s {
            "disabled" => Some(Mode::Disabled),
            "disconnected" => Some(Mode::Disconnected),
            "connected" => Some(Mode::Connected),
            _ => None,
        }
    }
}

#[derive(Serialize, Deserialize, Debug, Clone)]
struct BenchMetrics {
    scenario: String,
    mode: String,
    devtools_bytes: usize,
    devtools_subreports: Vec<(String, usize)>,
    jemalloc_allocated_bytes: usize,
    resident_bytes: usize,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
struct LeakMetrics {
    before_webview_bytes: usize,
    while_connected_bytes: usize,
    after_disconnect_bytes: usize,
    after_close_bytes: usize,
    after_close_subreports: Vec<(String, usize)>,
}

#[derive(Serialize, Deserialize, Debug)]
enum WorkerOutput {
    Scenario(BenchMetrics),
    Leak(LeakMetrics),
}

// ---------------------------------------------------------------------------
// Deterministic Local HTTP Server
// ---------------------------------------------------------------------------

struct LocalServer {
    port: u16,
    stop: Arc<AtomicBool>,
}

impl LocalServer {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("Failed to bind local HTTP server");
        let port = listener.local_addr().unwrap().port();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = stop.clone();

        thread::Builder::new()
            .name("BenchHttpServer".into())
            .spawn(move || {
                for stream in listener.incoming().flatten() {
                    if stop_flag.load(Ordering::Relaxed) {
                        break;
                    }
                    thread::spawn(move || handle_http_client(stream));
                }
            })
            .expect("Failed to spawn HTTP server thread");

        Self { port, stop }
    }

    fn url(&self, path: &str) -> Url {
        Url::parse(&format!("http://127.0.0.1:{}{}", self.port, path)).unwrap()
    }
}

impl Drop for LocalServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let _ = TcpStream::connect(("127.0.0.1", self.port));
    }
}

fn handle_http_client(mut stream: TcpStream) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let mut buf = [0u8; 4096];
    let mut req = Vec::new();
    loop {
        match stream.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                req.extend_from_slice(&buf[..n]);
                if req.windows(4).any(|w| w == b"\r\n\r\n") || req.len() > 16384 {
                    break;
                }
            }
            Err(_) => break,
        }
    }

    let req_line = String::from_utf8_lossy(&req);
    let path = req_line
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .unwrap_or("/");

    if path == "/favicon.ico" {
        let resp = "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
        let _ = stream.write_all(resp.as_bytes());
        return;
    }

    if path.starts_with("/api/payload") {
        let filler = "A".repeat(16 * 1024);
        let body = format!(r#"{{"ok":true,"path":"{path}","data":"{filler}"}}"#);
        let header = format!(
            "HTTP/1.1 200 OK\r\n\
             Content-Type: application/json\r\n\
             Cache-Control: no-store\r\n\
             X-Bench-Payload: devtools-network-test\r\n\
             Content-Length: {}\r\n\
             Connection: close\r\n\r\n",
            body.len()
        );
        let _ = stream.write_all(header.as_bytes());
        let _ = stream.write_all(body.as_bytes());
        return;
    }

    let body = if let Some(step) = path.strip_prefix("/nav/") {
        nav_page_html(step)
    } else if path == "/console" {
        console_page_html()
    } else if path == "/network" {
        network_page_html()
    } else if path == "/dom" {
        dom_page_html()
    } else if path == "/leak" {
        leak_page_html()
    } else {
        "<!DOCTYPE html><title>READY</title><body>ok</body>".to_string()
    };

    let header = format!(
        "HTTP/1.1 200 OK\r\n\
         Content-Type: text/html; charset=utf-8\r\n\
         Cache-Control: no-store\r\n\
         Content-Length: {}\r\n\
         Connection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(header.as_bytes());
    let _ = stream.write_all(body.as_bytes());
}

fn nav_page_html(step: &str) -> String {
    let js_comment = "/* inline script padding for SourceActor */ ".repeat(80);
    let mut nodes = String::new();
    for i in 0..40 {
        nodes.push_str(&format!(r#"<div class="item" data-idx="{i}">Nav {step} item {i}</div>"#));
    }
    format!(
        r#"<!DOCTYPE html>
<html>
<head>
  <meta charset="utf-8">
  <title>LOADING</title>
  <style>.item {{ padding: 2px; color: #222; }}</style>
</head>
<body>
  <h1>Navigation Step {step}</h1>
  <div id="list">{nodes}</div>
  <script>
    {js_comment}
    window.__navData = Array.from({{ length: 50 }}, (_, i) => "step-{step}-" + i);
    console.log("Loaded navigation step {step}");
    document.title = "READY:{step}";
  </script>
</body>
</html>"#
    )
}

fn console_page_html() -> String {
    r#"<!DOCTYPE html>
<html>
<head><meta charset="utf-8"><title>LOADING</title></head>
<body>
  <h1>Console Workload</h1>
  <script>
    window.runWorkload = function() {
      const pad = "x".repeat(128);
      for (let i = 0; i < 500; i++) {
        console.log("bench-console-msg-" + i, {
          index: i,
          tag: "item-" + i,
          payload: pad
        });
      }
      setTimeout(() => { document.title = "DONE"; }, 50);
    };
    document.title = "READY";
  </script>
</body>
</html>"#
        .to_string()
}

fn network_page_html() -> String {
    r#"<!DOCTYPE html>
<html>
<head><meta charset="utf-8"><title>LOADING</title></head>
<body>
  <h1>Network Workload</h1>
  <script>
    window.runWorkload = async function() {
      for (let batch = 0; batch < 8; batch++) {
        const reqs = [];
        for (let j = 0; j < 10; j++) {
          const idx = batch * 10 + j;
          reqs.push(
            fetch("/api/payload?i=" + idx, {
              method: "POST",
              headers: { "Content-Type": "application/json", "X-Req-Id": String(idx) },
              body: JSON.stringify({ index: idx, query: "bench-request-" + idx })
            }).then(r => r.text())
          );
        }
        await Promise.all(reqs);
      }
      setTimeout(() => { document.title = "DONE"; }, 50);
    };
    document.title = "READY";
  </script>
</body>
</html>"#
        .to_string()
}

fn dom_page_html() -> String {
    let mut initial_nodes = String::new();
    for i in 0..100 {
        initial_nodes.push_str(&format!(r#"<div id="n{i}" class="box">Node {i}</div>"#));
    }
    format!(
        r#"<!DOCTYPE html>
<html>
<head><meta charset="utf-8"><title>LOADING</title></head>
<body>
  <div id="container">{initial_nodes}</div>
  <script>
    window.runWorkload = function() {{
      const val = "v".repeat(64);
      const container = document.getElementById("container");
      const children = container.children;
      for (let i = 0; i < children.length; i++) {{
        for (let a = 0; a < 10; a++) {{
          children[i].setAttribute("data-mut-" + a, val + "-" + i + "-" + a);
        }}
      }}
      for (let k = 0; k < 200; k++) {{
        const s = document.createElement("span");
        s.textContent = "extra-" + k;
        container.appendChild(s);
      }}
      setTimeout(() => {{ document.title = "DONE"; }}, 50);
    }};
    document.title = "READY";
  </script>
</body>
</html>"#
    )
}

fn leak_page_html() -> String {
    let mut nodes = String::new();
    for i in 0..50 {
        nodes.push_str(&format!(r#"<div id="lk{i}" class="leak-node">Item {i}</div>"#));
    }
    format!(
        r#"<!DOCTYPE html>
<html>
<head><meta charset="utf-8"><title>LOADING</title></head>
<body>
  <div id="container">{nodes}</div>
  <script>
    window.runWorkload = async function() {{
      for (let i = 0; i < 100; i++) {{
        console.log("leak-check-log-" + i, {{ idx: i, text: "payload-" + i }});
      }}
      for (let i = 0; i < 15; i++) {{
        await fetch("/api/payload?leak=" + i).then(r => r.text());
      }}
      const children = document.getElementById("container").children;
      for (let i = 0; i < children.length; i++) {{
        children[i].setAttribute("data-inspected", "attr-" + i);
      }}
      setTimeout(() => {{ document.title = "DONE"; }}, 50);
    }};
    document.title = "READY";
  </script>
</body>
</html>"#
    )
}

// ---------------------------------------------------------------------------
// Simulated Firefox Remote Debugging Protocol Client
// ---------------------------------------------------------------------------

fn is_expandable_element(node: &Value) -> bool {
    let is_element = node.get("nodeType").and_then(Value::as_u64) == Some(1);
    let has_children = node.get("numChildren").and_then(Value::as_u64).unwrap_or(0) > 0;
    let has_inline_text = node.get("inlineTextChild").is_some();
    is_element && has_children && !has_inline_text
}

struct DevtoolsClient {
    stream: TcpStream,
    ready: Arc<AtomicBool>,
    failed: Arc<AtomicBool>,
    reader_handle: Option<JoinHandle<()>>,
}

impl DevtoolsClient {
    fn connect(port: u16) -> Self {
        let stream = TcpStream::connect(("127.0.0.1", port))
            .expect("Failed to connect to Servo devtools TCP port");
        let mut worker_stream = stream.try_clone().expect("Failed to clone TcpStream");
        let ready = Arc::new(AtomicBool::new(false));
        let failed = Arc::new(AtomicBool::new(false));
        let ready_flag = ready.clone();
        let failed_flag = failed.clone();

        let handle = thread::Builder::new()
            .name("BenchDevtoolsClient".into())
            .spawn(move || {
                // 1. Read initial root greeting packet
                let Some(_greeting) = read_packet(&mut worker_stream) else {
                    eprintln!("[devtools-client] EOF reading root greeting");
                    failed_flag.store(true, Ordering::SeqCst);
                    return;
                };

                // 2. listTabs -> pick the latest top-level tab
                let Some(tabs_reply) = send_and_wait_reply(
                    &mut worker_stream,
                    "root",
                    json!({ "to": "root", "type": "listTabs" }),
                ) else {
                    eprintln!("[devtools-client] Failed on listTabs");
                    failed_flag.store(true, Ordering::SeqCst);
                    return;
                };

                let Some(tab_actor) = tabs_reply
                    .get("tabs")
                    .and_then(Value::as_array)
                    .and_then(|tabs| tabs.last())
                    .and_then(|tab| tab.get("actor"))
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                else {
                    eprintln!("[devtools-client] No tabs found in listTabs: {tabs_reply}");
                    failed_flag.store(true, Ordering::SeqCst);
                    return;
                };

                // 3. getTarget -> extract inspectorActor
                let target_reply = send_and_wait_reply(
                    &mut worker_stream,
                    &tab_actor,
                    json!({ "to": tab_actor, "type": "getTarget" }),
                );
                let inspector_actor = target_reply
                    .as_ref()
                    .and_then(|r| r.get("frame"))
                    .and_then(|f| f.get("inspectorActor"))
                    .and_then(Value::as_str)
                    .map(str::to_owned);

                // 4. getWatcher -> watchTargets + watchResources
                if let Some(watcher_reply) = send_and_wait_reply(
                    &mut worker_stream,
                    &tab_actor,
                    json!({ "to": tab_actor, "type": "getWatcher" }),
                ) && let Some(watcher_actor) = watcher_reply.get("actor").and_then(Value::as_str)
                {
                    let watcher_actor = watcher_actor.to_owned();
                    let _ = send_and_wait_reply(
                        &mut worker_stream,
                        &watcher_actor,
                        json!({
                            "to": watcher_actor,
                            "type": "watchTargets",
                            "targetType": "frame"
                        }),
                    );
                    let _ = send_and_wait_reply(
                        &mut worker_stream,
                        &watcher_actor,
                        json!({
                            "to": watcher_actor,
                            "type": "watchResources",
                            "resourceTypes": [
                                "console-message",
                                "network-event",
                                "document-event",
                                "source",
                                "error-message"
                            ]
                        }),
                    );
                }

                // 5. Walk expandable DOM containers via InspectorActor -> WalkerActor
                if let Some(inspector_actor) = inspector_actor
                    && let Some(walker_reply) = send_and_wait_reply(
                        &mut worker_stream,
                        &inspector_actor,
                        json!({ "to": inspector_actor, "type": "getWalker" }),
                    )
                    && let Some(walker_actor) = walker_reply
                        .get("walker")
                        .and_then(|w| w.get("actor"))
                        .and_then(Value::as_str)
                {
                    let walker_actor = walker_actor.to_owned();
                    if let Some(doc_el_reply) = send_and_wait_reply(
                        &mut worker_stream,
                        &walker_actor,
                        json!({ "to": walker_actor, "type": "documentElement" }),
                    ) && let Some(doc_el_actor) = doc_el_reply
                        .get("node")
                        .and_then(|n| n.get("actor"))
                        .and_then(Value::as_str)
                    {
                        let doc_el_actor = doc_el_actor.to_owned();
                        if let Some(children_reply) = send_and_wait_reply(
                            &mut worker_stream,
                            &walker_actor,
                            json!({
                                "to": walker_actor,
                                "type": "children",
                                "node": doc_el_actor
                            }),
                        ) && let Some(nodes) =
                            children_reply.get("nodes").and_then(Value::as_array)
                        {
                            for node in nodes {
                                if !is_expandable_element(node) {
                                    continue;
                                }
                                let is_body = node
                                    .get("nodeName")
                                    .and_then(Value::as_str)
                                    .is_some_and(|n| n.eq_ignore_ascii_case("BODY"));
                                if !is_body {
                                    continue;
                                }
                                if let Some(body_actor) = node.get("actor").and_then(Value::as_str)
                                    && let Some(sub_reply) = send_and_wait_reply(
                                        &mut worker_stream,
                                        &walker_actor,
                                        json!({
                                            "to": walker_actor,
                                            "type": "children",
                                            "node": body_actor
                                        }),
                                    )
                                    && let Some(sub_nodes) =
                                        sub_reply.get("nodes").and_then(Value::as_array)
                                {
                                    for sub in sub_nodes {
                                        if !is_expandable_element(sub) {
                                            continue;
                                        }
                                        if let Some(sub_actor) =
                                            sub.get("actor").and_then(Value::as_str)
                                        {
                                            let _ = send_and_wait_reply(
                                                &mut worker_stream,
                                                &walker_actor,
                                                json!({
                                                    "to": walker_actor,
                                                    "type": "children",
                                                    "node": sub_actor
                                                }),
                                            );
                                        }
                                    }
                                }
                            }
                        }
                    }
                }

                ready_flag.store(true, Ordering::SeqCst);

                // Keep draining async event packets until socket closes
                while read_packet(&mut worker_stream).is_some() {}
            })
            .expect("Failed to spawn DevtoolsClient thread");

        Self {
            stream,
            ready,
            failed,
            reader_handle: Some(handle),
        }
    }

    fn is_ready(&self) -> bool {
        assert!(
            !self.failed.load(Ordering::SeqCst),
            "DevtoolsClient handshake failed (see stderr above)"
        );
        self.ready.load(Ordering::SeqCst)
    }

    fn disconnect(mut self) {
        let _ = self.stream.shutdown(Shutdown::Both);
        if let Some(handle) = self.reader_handle.take() {
            let _ = handle.join();
        }
    }
}

fn write_packet(stream: &mut TcpStream, msg: &Value) -> bool {
    let Ok(s) = serde_json::to_string(msg) else {
        return false;
    };
    write!(stream, "{}:{}", s.len(), s).is_ok() && stream.flush().is_ok()
}

fn read_packet(stream: &mut TcpStream) -> Option<Value> {
    let mut len_bytes = Vec::with_capacity(16);
    let mut byte = [0u8; 1];
    loop {
        match stream.read(&mut byte) {
            Ok(0) | Err(_) => return None,
            Ok(_) if byte[0] == b':' => break,
            Ok(_) => {
                len_bytes.push(byte[0]);
                if len_bytes.len() > 16 {
                    return None;
                }
            }
        }
    }
    let len: usize = std::str::from_utf8(&len_bytes).ok()?.parse().ok()?;
    let mut payload = vec![0u8; len];
    stream.read_exact(&mut payload).ok()?;
    serde_json::from_slice(&payload).ok()
}

fn send_and_wait_reply(stream: &mut TcpStream, expected_from: &str, msg: Value) -> Option<Value> {
    if !write_packet(stream, &msg) {
        return None;
    }
    loop {
        let pkt = read_packet(stream)?;
        let from_matches = pkt.get("from").and_then(Value::as_str) == Some(expected_from);
        let is_async_event = pkt.get("type").is_some();
        if from_matches && !is_async_event {
            if let Some(err) = pkt.get("error") {
                eprintln!("[devtools-client] Protocol error for {msg}: {err}");
            }
            return Some(pkt);
        }
    }
}

// ---------------------------------------------------------------------------
// Embedded Headless Servo Harness
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct DummyWaker;
impl EventLoopWaker for DummyWaker {
    fn clone_box(&self) -> Box<dyn EventLoopWaker> {
        Box::new(self.clone())
    }
    fn wake(&self) {}
}

struct BenchServoDelegate {
    devtools_started: Arc<AtomicBool>,
}

impl ServoDelegate for BenchServoDelegate {
    fn notify_devtools_server_started(&self, _port: u16, _token: String) {
        self.devtools_started.store(true, Ordering::SeqCst);
    }

    fn request_devtools_connection(&self, request: AllowOrDenyRequest) {
        request.allow();
    }
}

#[derive(Default)]
struct BenchWebViewDelegate {
    loaded: Cell<bool>,
}

impl WebViewDelegate for BenchWebViewDelegate {
    fn notify_new_frame_ready(&self, webview: WebView) {
        webview.paint();
    }

    fn notify_load_status_changed(&self, _webview: WebView, status: LoadStatus) {
        if matches!(status, LoadStatus::Complete | LoadStatus::Stopped) {
            self.loaded.set(true);
        }
    }
}

fn pick_free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .expect("Failed to pick free port")
        .local_addr()
        .unwrap()
        .port()
}

struct Harness {
    servo: Servo,
    rendering_context: Rc<dyn RenderingContext>,
    devtools_port: Option<u16>,
}

impl Harness {
    fn new(enable_devtools: bool) -> Self {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();

        let rendering_context: Rc<dyn RenderingContext> = Rc::new(
            SoftwareRenderingContext::new(PhysicalSize::new(500, 500))
                .expect("Failed to create SoftwareRenderingContext"),
        );
        rendering_context
            .make_current()
            .expect("make_current failed");

        let devtools_port = enable_devtools.then(pick_free_port);

        let mut prefs = Preferences::default();
        prefs.network_http_proxy_uri = String::new();
        prefs.network_https_proxy_uri = String::new();
        if let Some(port) = devtools_port {
            prefs.devtools_server_enabled = true;
            prefs.devtools_server_listen_address = format!("127.0.0.1:{port}");
        } else {
            prefs.devtools_server_enabled = false;
        }

        let devtools_started = Arc::new(AtomicBool::new(false));
        let servo = ServoBuilder::default()
            .preferences(prefs)
            .event_loop_waker(Box::new(DummyWaker))
            .build();
        servo.set_delegate(Rc::new(BenchServoDelegate {
            devtools_started: devtools_started.clone(),
        }));

        let harness = Self {
            servo,
            rendering_context,
            devtools_port,
        };

        if enable_devtools {
            harness.spin_until("devtools_started", Duration::from_secs(10), || {
                devtools_started.load(Ordering::SeqCst)
            });
        }

        harness
    }

    fn spin_until(&self, label: &str, timeout: Duration, cond: impl Fn() -> bool) {
        let start = Instant::now();
        while !cond() {
            assert!(
                start.elapsed() < timeout,
                "Timed out waiting for: {label}"
            );
            self.servo.spin_event_loop();
            thread::sleep(Duration::from_millis(2));
        }
    }

    fn spin_for(&self, duration: Duration) {
        let start = Instant::now();
        while start.elapsed() < duration {
            self.servo.spin_event_loop();
            thread::sleep(Duration::from_millis(2));
        }
    }

    fn measure(&self) -> (usize, Vec<(String, usize)>, usize, usize) {
        let report_slot: Arc<Mutex<Option<MemoryReportResult>>> = Arc::default();
        let slot_clone = report_slot.clone();
        let callback = GenericCallback::new(move |res| {
            if let Ok(report) = res {
                *slot_clone.lock().unwrap() = Some(report);
            }
        })
        .expect("Failed to create memory report callback");

        self.servo.create_memory_report(callback);
        self.spin_until("create_memory_report", Duration::from_secs(15), || {
            report_slot.lock().unwrap().is_some()
        });

        let result = report_slot.lock().unwrap().take().unwrap();
        let mut devtools_bytes = 0usize;
        let mut devtools_subreports = Vec::new();
        let mut jemalloc_allocated_bytes = 0usize;
        let mut resident_bytes = 0usize;

        for process in &result.results {
            for r in &process.reports {
                if r.path.first().map(String::as_str) == Some("devtools") {
                    devtools_bytes += r.size;
                    devtools_subreports.push((r.path.join("/"), r.size));
                } else if r.path == ["jemalloc-heap-allocated"] {
                    jemalloc_allocated_bytes = r.size;
                } else if r.path == ["resident"] {
                    resident_bytes = r.size;
                }
            }
        }
        devtools_subreports.sort_by(|a, b| b.1.cmp(&a.1));
        (
            devtools_bytes,
            devtools_subreports,
            jemalloc_allocated_bytes,
            resident_bytes,
        )
    }
}

// ---------------------------------------------------------------------------
// Scenario Execution (Worker Process)
// ---------------------------------------------------------------------------

fn run_scenario_worker(scenario: Scenario, mode: Mode) -> BenchMetrics {
    let server = LocalServer::start();
    let harness = Harness::new(mode != Mode::Disabled);

    let delegate = Rc::new(BenchWebViewDelegate::default());
    let initial_url = match scenario {
        Scenario::Navigation => server.url("/nav/0"),
        Scenario::Console => server.url("/console"),
        Scenario::Network => server.url("/network"),
        Scenario::DomMutations => server.url("/dom"),
    };
    let expected_ready = if scenario == Scenario::Navigation {
        "READY:0"
    } else {
        "READY"
    };

    let webview = WebViewBuilder::new(&harness.servo, harness.rendering_context.clone())
        .delegate(delegate)
        .url(initial_url)
        .build();
    webview.show();

    harness.spin_until("initial_page_ready", Duration::from_secs(20), || {
        webview.page_title().as_deref() == Some(expected_ready)
    });

    let client = if mode == Mode::Connected {
        let c = DevtoolsClient::connect(harness.devtools_port.unwrap());
        harness.spin_until("devtools_client_handshake", Duration::from_secs(15), || {
            c.is_ready()
        });
        Some(c)
    } else {
        None
    };

    match scenario {
        Scenario::Navigation => {
            for step in 1..=15 {
                let target_title = format!("READY:{step}");
                let step_label = format!("nav_step_{step}");
                webview.load(server.url(&format!("/nav/{step}")));
                harness.spin_until(&step_label, Duration::from_secs(20), || {
                    webview.page_title().as_deref() == Some(target_title.as_str())
                });
            }
        }
        Scenario::Console | Scenario::Network | Scenario::DomMutations => {
            webview.evaluate_javascript("window.runWorkload()", |_| {});
            harness.spin_until("workload_done", Duration::from_secs(30), || {
                webview.page_title().as_deref() == Some("DONE")
            });
        }
    }

    // Allow async IPC channels (network/console/DOM updates) to flush into DevTools
    harness.spin_for(Duration::from_millis(250));

    let (devtools_bytes, devtools_subreports, jemalloc_allocated_bytes, resident_bytes) =
        harness.measure();

    if let Some(c) = client {
        c.disconnect();
    }

    BenchMetrics {
        scenario: scenario.as_str().to_owned(),
        mode: mode.as_str().to_owned(),
        devtools_bytes,
        devtools_subreports,
        jemalloc_allocated_bytes,
        resident_bytes,
    }
}

fn run_leak_worker() -> LeakMetrics {
    let server = LocalServer::start();
    let harness = Harness::new(true);

    // Keep one baseline about:blank webview alive so we can measure before & after target WebView
    let keepalive_delegate = Rc::new(BenchWebViewDelegate::default());
    let keepalive_webview =
        WebViewBuilder::new(&harness.servo, harness.rendering_context.clone())
            .delegate(keepalive_delegate.clone())
            .build();
    keepalive_webview.show();
    harness.spin_until("keepalive_loaded", Duration::from_secs(10), || {
        keepalive_delegate.loaded.get()
    });
    harness.spin_for(Duration::from_millis(100));

    let (before_webview_bytes, _, _, _) = harness.measure();

    // Open target WebView, connect DevTools client, run activity
    let while_connected_bytes;
    let after_disconnect_bytes;
    {
        let target_delegate = Rc::new(BenchWebViewDelegate::default());
        let target_webview =
            WebViewBuilder::new(&harness.servo, harness.rendering_context.clone())
                .delegate(target_delegate)
                .url(server.url("/leak"))
                .build();
        target_webview.show();
        harness.spin_until("leak_page_ready", Duration::from_secs(20), || {
            target_webview.page_title().as_deref() == Some("READY")
        });

        let client = DevtoolsClient::connect(harness.devtools_port.unwrap());
        harness.spin_until("leak_client_handshake", Duration::from_secs(15), || {
            client.is_ready()
        });

        target_webview.evaluate_javascript("window.runWorkload()", |_| {});
        harness.spin_until("leak_workload_done", Duration::from_secs(25), || {
            target_webview.page_title().as_deref() == Some("DONE")
        });
        harness.spin_for(Duration::from_millis(250));

        (while_connected_bytes, _, _, _) = harness.measure();

        // Disconnect client while target WebView is still open
        client.disconnect();
        harness.spin_for(Duration::from_millis(300));
        (after_disconnect_bytes, _, _, _) = harness.measure();

        // `target_webview` drops at the end of this block -> sends CloseWebView!
    }

    harness.spin_for(Duration::from_millis(500));
    let (after_close_bytes, after_close_subreports, _, _) = harness.measure();

    LeakMetrics {
        before_webview_bytes,
        while_connected_bytes,
        after_disconnect_bytes,
        after_close_bytes,
        after_close_subreports,
    }
}

// ---------------------------------------------------------------------------
// Coordinator Mode (Spawns Isolated Worker Processes & Formats Report)
// ---------------------------------------------------------------------------

fn spawn_worker(args: &[&str]) -> WorkerOutput {
    let exe = env::current_exe().expect("Failed to determine current_exe");
    let output = Command::new(exe)
        .args(args)
        .output()
        .expect("Failed to execute worker process");

    let stdout = String::from_utf8_lossy(&output.stdout);
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        panic!(
            "Worker {:?} failed with status {}:\nSTDOUT:\n{}\nSTDERR:\n{}",
            args, output.status, stdout, stderr
        );
    }

    let line = stdout
        .lines()
        .find_map(|l| l.strip_prefix(RESULT_PREFIX))
        .unwrap_or_else(|| panic!("Worker {:?} produced no result line:\n{}", args, stdout));

    serde_json::from_str(line).expect("Failed to parse WorkerOutput JSON")
}

fn fmt_kib(bytes: usize) -> String {
    format!("{:.2} KiB", bytes as f64 / 1024.0)
}

fn fmt_mib(bytes: usize) -> String {
    format!("{:.2} MiB", bytes as f64 / (1024.0 * 1024.0))
}

fn main() {
    let args: Vec<String> = env::args().collect();

    // Child worker mode
    if args.get(1).map(String::as_str) == Some("--worker") {
        let kind = args.get(2).map(String::as_str).unwrap_or("");
        let out = if kind == "leak" {
            WorkerOutput::Leak(run_leak_worker())
        } else {
            let scenario = Scenario::from_str(kind).expect("Unknown scenario");
            let mode =
                Mode::from_str(args.get(3).map(String::as_str).unwrap_or("")).expect("Unknown mode");
            WorkerOutput::Scenario(run_scenario_worker(scenario, mode))
        };
        println!("{RESULT_PREFIX}{}", serde_json::to_string(&out).unwrap());
        return;
    }

    // Optional filter: `--only <navigation|console|network|dom-mutations|leak>`
    let only = args
        .windows(2)
        .find(|w| w[0] == "--only")
        .map(|w| w[1].as_str());

    println!("Running Servo DevTools Memory Benchmark Suite...\n");

    let mut rows: Vec<BenchMetrics> = Vec::new();
    for scenario in Scenario::all() {
        if let Some(filter) = only
            && filter != scenario.as_str()
        {
            continue;
        }
        for mode in Mode::all() {
            eprint!("  -> {:<15} [{:<12}] ... ", scenario.as_str(), mode.as_str());
            let _ = std::io::stderr().flush();
            if let WorkerOutput::Scenario(m) =
                spawn_worker(&["--worker", scenario.as_str(), mode.as_str()])
            {
                eprintln!(
                    "devtools={:>10}, jemalloc={:>9}, rss={:>9}",
                    fmt_kib(m.devtools_bytes),
                    fmt_mib(m.jemalloc_allocated_bytes),
                    fmt_mib(m.resident_bytes)
                );
                rows.push(m);
            }
        }
    }

    let leak = if only.is_none() || only == Some("leak") {
        eprint!("  -> {:<15} [{:<12}] ... ", "webview-leak", "lifecycle");
        let _ = std::io::stderr().flush();
        if let WorkerOutput::Leak(l) = spawn_worker(&["--worker", "leak"]) {
            let leaked = l.after_close_bytes.saturating_sub(l.before_webview_bytes);
            eprintln!("leaked={} after closing WebView", fmt_kib(leaked));
            Some(l)
        } else {
            None
        }
    } else {
        None
    };

    let mut md = String::new();
    md.push_str("# Servo DevTools Baseline Memory Report\n\n");
    if !rows.is_empty() {
        md.push_str("## 1. Workload Scenarios (Disabled vs. Disconnected vs. Connected)\n\n");
        md.push_str("| Scenario | Mode | `devtools` (`about:memory`) | `jemalloc-heap-allocated` | `resident` (RSS) |\n");
        md.push_str("| :--- | :--- | ---: | ---: | ---: |\n");
        for r in &rows {
            md.push_str(&format!(
                "| `{}` | `{}` | {} | {} | {} |\n",
                r.scenario,
                r.mode,
                fmt_kib(r.devtools_bytes),
                fmt_mib(r.jemalloc_allocated_bytes),
                fmt_mib(r.resident_bytes),
            ));
        }
        md.push('\n');
    }

    if let Some(l) = &leak {
        let retained_disconnect = l
            .after_disconnect_bytes
            .saturating_sub(l.before_webview_bytes);
        let leaked_after_close = l.after_close_bytes.saturating_sub(l.before_webview_bytes);
        md.push_str("## 2. WebView Lifecycle Leak Check\n\n");
        md.push_str("| Checkpoint | `devtools` (`about:memory`) | Delta vs. Baseline |\n");
        md.push_str("| :--- | ---: | ---: |\n");
        md.push_str(&format!(
            "| 1. Baseline (before opening target WebView) | {} | — |\n",
            fmt_kib(l.before_webview_bytes)
        ));
        md.push_str(&format!(
            "| 2. Target WebView open + client connected | {} | +{} |\n",
            fmt_kib(l.while_connected_bytes),
            fmt_kib(l.while_connected_bytes.saturating_sub(l.before_webview_bytes))
        ));
        md.push_str(&format!(
            "| 3. After client disconnected (WebView still open) | {} | +{} |\n",
            fmt_kib(l.after_disconnect_bytes),
            fmt_kib(retained_disconnect)
        ));
        md.push_str(&format!(
            "| 4. After target WebView closed | {} | **+{} (leaked)** |\n\n",
            fmt_kib(l.after_close_bytes),
            fmt_kib(leaked_after_close)
        ));
    }

    println!("\n{md}");
    if only.is_none() {
        fs::write("baseline_results.md", &md).expect("Failed to write baseline_results.md");
        println!("Saved Markdown report to baseline_results.md");
    }
}
