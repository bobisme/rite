mod common;
use common::TestProject;
use serde_json::{Value, json};
use std::{
    io::{BufRead, BufReader, Write},
    process::{Child, Command, Stdio},
    sync::mpsc,
    time::Duration,
};

struct Client(Child, mpsc::Receiver<Value>);
impl Client {
    fn new(project: &TestProject, agent: &str) -> Self {
        let mut child = Command::new(common::rite_bin())
            .args(["mcp", "--agent", agent])
            .env("RITE_DATA_DIR", project.data_path())
            .current_dir(project.work_dir())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let stdout = child.stdout.take().unwrap();
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if tx.send(serde_json::from_str(&line).unwrap()).is_err() {
                    break;
                }
            }
        });
        Self(child, rx)
    }
    fn write(&mut self, msg: Value) {
        writeln!(self.0.stdin.as_mut().unwrap(), "{msg}").unwrap();
    }
    fn read(&self) -> Value {
        self.1.recv_timeout(Duration::from_secs(8)).unwrap()
    }
    fn request(&mut self, method: &str, params: Value) -> Value {
        self.write(json!({"jsonrpc":"2.0","id":1,"method":method,"params":params}));
        self.read()
    }
    fn call(&mut self, name: &str, args: Value) -> Value {
        self.request("tools/call", json!({"name":name,"arguments":args}))["result"].clone()
    }
    fn ok(&mut self, name: &str, args: Value) -> Value {
        let r = self.call(name, args);
        assert!(r["structuredContent"].is_object(), "{r}");
        r["structuredContent"].clone()
    }
}
impl Drop for Client {
    fn drop(&mut self) {
        self.0.stdin.take();
        self.0.wait().unwrap();
    }
}

#[test]
fn discovery_is_passive_and_tools_are_identity_bound() {
    let p = TestProject::new();
    let mut probe = Client::new(&p, "alice");
    assert_eq!(
        probe.request("initialize", json!({"protocolVersion":"2025-06-18"}))["result"]["protocolVersion"],
        "2025-06-18"
    );
    assert_eq!(
        probe.request("tools/list", json!({}))["result"]["tools"]
            .as_array()
            .unwrap()
            .len(),
        9
    );
    let mut a = Client::new(&p, "alice");
    let mut b = Client::new(&p, "bob");
    a.ok("status", json!({"text":"working"}));
    assert_eq!(probe.call("agents", json!({}))["isError"], true);
    let roster = b.ok("agents", json!({}));
    assert!(
        roster["agents"]
            .as_array()
            .unwrap()
            .iter()
            .any(|s| s["agent"] == "alice" && s["status"] == "working")
    );
    let id = a.ok("claim", json!({"pattern":"src/**"}))["id"].clone();
    assert_eq!(b.call("claim", json!({"pattern":"src/a"}))["isError"], true);
    assert_eq!(b.call("release", json!({"id":id}))["isError"], true);
    a.ok("release", json!({"id":id}));
    assert_eq!(
        a.call("send", json!({"text":"oops","from":"bob"}))["isError"],
        true
    );
    let msg = a.ok("ask", json!({"text":"ready? @eve","agent":"bob"}));
    let mut eve = Client::new(&p, "eve");
    assert_eq!(eve.ok("inbox", json!({}))["messages"], json!([]));
    assert_eq!(
        eve.call("handle", json!({"reply_to":msg["id"],"text":"no"}))["isError"],
        true
    );
    let reply = b.ok("handle", json!({"reply_to":msg["id"],"text":"yes"}));
    assert_eq!(reply["reply_to"], msg["id"]);
    assert_eq!(a.ok("inbox", json!({}))["messages"][0], reply);
    drop(a);
    probe.ok("agents", json!({}));
}

#[test]
fn live_events_and_scoped_replies() {
    let mut p = TestProject::new();
    let bob = p.agent("bob");
    bob.send("elsewhere", "@alice old").assert_success();
    let mut a = Client::new(&p, "alice");
    assert!(a.request("server/discover",json!({}))["result"]["capabilities"]["extensions"]["io.modelcontextprotocol/events"].is_object());
    let name = a.request("events/list", json!({}))["result"]["events"][0]["name"].clone();
    assert_eq!(
        a.request("events/stream", json!({"name":name,"arguments":{}}))["method"],
        "notifications/events/active"
    );
    bob.send("@eve", "@alice secret").assert_success();
    bob.send("elsewhere", "@alice new").assert_success();
    let event = a.read();
    assert_eq!(event["method"], "notifications/events/event");
    assert_eq!(event["params"]["data"]["text"], "@alice new");
    a.write(json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":1}}));
    let reply = a.ok(
        "handle",
        json!({"reply_to":event["params"]["eventId"],"text":"yes"}),
    );
    assert_eq!(reply["channel"], "elsewhere");
    assert_eq!(reply["text"], "@bob yes");
    bob.send("general", "@alice again").assert_success();
    assert!(a.1.recv_timeout(Duration::from_millis(700)).is_err());
    assert_eq!(
        a.ok("history", json!({}))["messages"][0]["text"],
        "@alice again"
    );
}
