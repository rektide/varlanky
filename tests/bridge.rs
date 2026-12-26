use std::{os::unix::fs::PermissionsExt, path::Path, process::Stdio, time::Duration};

use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::{UnixListener, UnixStream},
    process::{Child, Command},
    time::{sleep, timeout},
};

const BIN: &str = env!("CARGO_BIN_EXE_varlankymcp");
const LIMIT: Duration = Duration::from_secs(5);
const IDL: &str = r#"
interface dev.example.Store
# Options for writing.
type Options (mode: (add, replace), weights: [string]float)
# Write one record.
method Put(
    # Record identifier.
    key: string,
    data: []int,
    options: Options,
    note: ?string
) -> (written: int)
method Hidden() -> ()
error Conflict(key: string)
"#;

async fn expect_call(listener: &UnixListener, method: &str, reply: Value) -> Value {
    let (stream, _) = listener.accept().await.unwrap();
    let mut reader = BufReader::new(stream);
    let mut frame = Vec::new();
    reader.read_until(0, &mut frame).await.unwrap();
    assert_eq!(frame.pop(), Some(0));
    let call: Value = serde_json::from_slice(&frame).unwrap();
    assert_eq!(call["method"], method);
    assert_eq!(call.as_object().unwrap().len(), 2, "expected unary call");
    // Newlines inside Varlink frames must not act as delimiters.
    reader.get_mut().write_all(format!("{reply:#}\0").as_bytes()).await.unwrap();
    call["parameters"].clone()
}

async fn mcp(socket: &Path, methods: &[&str], requests: &[Value]) -> Vec<Value> {
    let mut command = Command::new(BIN);
    command.arg("mcp").arg(socket);
    for method in methods {
        command.args(["--method", method]);
    }
    let mut child = command.stdin(Stdio::piped()).stdout(Stdio::piped()).kill_on_drop(true).spawn().unwrap();
    let mut stdin = child.stdin.take().unwrap();
    for request in requests {
        stdin.write_all(format!("{request}\n").as_bytes()).await.unwrap();
    }
    drop(stdin);
    let output = timeout(LIMIT, child.wait_with_output()).await.unwrap().unwrap();
    assert!(output.status.success());
    String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(|s| serde_json::from_str(s).unwrap())
        .collect()
}

fn init() -> [Value; 2] {
    [
        json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{
            "protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"test","version":"1"}
        }}),
        json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
    ]
}

#[tokio::test]
async fn typed_projection_validates_before_dispatch_and_keeps_error_planes_distinct() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("store");
    let listener = UnixListener::bind(&socket).unwrap();
    let args = json!({"key":"A","data":[3],"options":{"mode":"add","weights":{"x":0.5}}});
    let expected = args.clone();
    let service = tokio::spawn(async move {
        expect_call(
            &listener,
            "org.varlink.service.GetInfo",
            json!({"parameters":{
                "interfaces":["org.varlink.service","dev.example.Other","dev.example.Store"]
            }}),
        )
        .await;
        let iface = expect_call(
            &listener,
            "org.varlink.service.GetInterfaceDescription",
            json!({"parameters":{"description":IDL}}),
        )
        .await;
        assert_eq!(iface, json!({"interface":"dev.example.Store"}));
        for reply in [
            json!({"parameters":{"written":1}}),
            json!({"error":"dev.example.Store.Conflict","parameters":{"key":"A"}}),
            json!({"continues":true,"parameters":{"written":1}}),
            json!({"parameters":{"written":false}}),
        ] {
            assert_eq!(expect_call(&listener, "dev.example.Store.Put", reply).await, expected);
        }
    });
    let [initialize, initialized] = init();
    let put = |id: i32, args: &Value| {
        json!({"jsonrpc":"2.0","id":id,"method":"tools/call",
        "params":{"name":"dev.example.Store.Put","arguments":args}})
    };
    let mut bad = args.clone();
    bad["options"]["mode"] = json!("erase");
    let responses = mcp(
        &socket,
        &["dev.example.Store.Put"],
        &[
            initialize,
            initialized,
            json!({"jsonrpc":"2.0","id":"catalog","method":"tools/list"}),
            json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"dev.example.Store.Hidden"}}),
            put(4, &bad),
            put(5, &args),
            put(6, &args),
            put(7, &args),
            put(8, &args),
        ],
    )
    .await;
    timeout(LIMIT, service).await.unwrap().unwrap();
    assert_eq!(responses.len(), 8);
    assert_eq!(responses[0]["result"]["protocolVersion"], "2025-06-18");
    assert_eq!(responses[1]["id"], "catalog");
    let tools = responses[1]["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0]["description"], "Write one record.");
    let input = &tools[0]["inputSchema"];
    assert_eq!(input["properties"]["key"]["description"], "Record identifier.");
    assert_eq!(input["required"], json!(["key", "data", "options"]));
    assert_eq!(input["$defs"]["Options"]["properties"]["mode"]["enum"], json!(["add", "replace"]));
    assert_eq!(responses[2]["error"]["code"], -32602);
    assert_eq!(responses[3]["result"]["isError"], true);
    assert_eq!(responses[4]["result"]["structuredContent"], json!({"written":1}));
    assert_eq!(responses[5]["result"]["isError"], true);
    assert_eq!(
        responses[5]["result"]["_meta"]["varlinkError"],
        json!({"error":"dev.example.Store.Conflict","parameters":{"key":"A"}})
    );
    assert_eq!(responses[6]["error"]["code"], -32001);
    assert_eq!(responses[7]["error"]["data"], json!({"written":false}));
}

async fn launch(socket: &Path, command: &[&str]) -> (Child, BufReader<UnixStream>) {
    let mut child = Command::new(BIN)
        .arg("varlink")
        .arg(socket)
        .args(["--timeout", "1", "--"])
        .args(command)
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let stream = timeout(LIMIT, async {
        loop {
            if let Ok(stream) = UnixStream::connect(socket).await {
                break stream;
            }
            assert!(child.try_wait().unwrap().is_none());
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    (child, BufReader::new(stream))
}

async fn call(stream: &mut BufReader<UnixStream>, request: Value) -> Value {
    stream.get_mut().write_all(format!("{request}\0").as_bytes()).await.unwrap();
    let mut frame = Vec::new();
    timeout(LIMIT, stream.read_until(0, &mut frame)).await.unwrap().unwrap();
    assert_eq!(frame.pop(), Some(0));
    serde_json::from_slice(&frame).unwrap()
}

#[tokio::test]
async fn reverse_serves_pages_content_and_errors_on_one_ordered_connection() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("tools");
    let (_child, mut peer) = launch(&socket, &["python3", "examples/tools.py"]).await;
    assert_eq!(socket.metadata().unwrap().permissions().mode() & 0o777, 0o600);
    let list = json!({"method":"io.github.rektide.MCP.ListTools","more":true});
    let first = call(&mut peer, list).await;
    let page = &first["parameters"]["result"];
    assert_eq!(page["tools"][0]["inputSchema"]["required"], json!(["text"]));
    let second = call(
        &mut peer,
        json!({"method":"io.github.rektide.MCP.ListTools",
        "parameters":{"cursor":page["nextCursor"]}}),
    )
    .await;
    assert_eq!(second["parameters"]["result"]["tools"][0]["name"], "upper");
    let mut request = json!({"method":"io.github.rektide.MCP.CallTool",
        "parameters":{"name":"upper","arguments":{"text":"café\n"}}});
    let result = call(&mut peer, request.clone()).await;
    assert_eq!(
        result["parameters"]["result"],
        json!({
            "content":[{"type":"text","text":"CAFÉ\n"}],"structuredContent":{"text":"CAFÉ\n"},
            "_meta":{"operation":"upper"}
        })
    );
    request["parameters"]["arguments"] = json!({});
    let failure = call(&mut peer, request.clone()).await;
    assert_eq!(failure["parameters"]["result"]["isError"], true);
    request["parameters"]["name"] = json!("missing");
    let error = call(&mut peer, request.clone()).await;
    assert_eq!(error["error"], "io.github.rektide.MCP.RpcError");
    assert_eq!(error["parameters"]["error"]["data"]["name"], "missing");
    request["upgrade"] = json!(true);
    assert_eq!(call(&mut peer, request).await["error"], "io.github.rektide.MCP.UnsupportedMode");
    peer.get_mut()
        .write_all(b"{\"method\":\"org.varlink.service.GetInfo\",\"oneway\":true}\0")
        .await
        .unwrap();
    let description = call(
        &mut peer,
        json!({"method":"org.varlink.service.GetInterfaceDescription",
        "parameters":{"interface":"io.github.rektide.MCP"}}),
    )
    .await;
    assert_eq!(
        description["parameters"]["description"],
        include_str!("../interfaces/io.github.rektide.MCP.varlink")
    );
    let [initialize, initialized] = init();
    let responses = mcp(&socket, &[], &[initialize, initialized, json!({"jsonrpc":"2.0","id":2,"method":"tools/list"})]).await;
    assert_eq!(responses[1]["result"]["tools"].as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn timeout_retires_the_session_instead_of_replaying() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("tools");
    let server = r#"
import json, sys
req = json.loads(input())
print(json.dumps({"jsonrpc":"2.0", "id":req["id"], "result":{
    "protocolVersion":"2025-11-25", "capabilities":{"tools":{}},
    "serverInfo":{"name":"stall","version":"1"}}}), flush=True)
assert json.loads(input())["method"] == "notifications/initialized"
req = json.loads(input())
print('{"jsonrpc":"2.0","id":"server","method":"ping"}', flush=True)
assert json.loads(input()) == {"jsonrpc":"2.0","id":"server","result":{}}
sys.stdin.read()
"#;
    let (_child, mut peer) = launch(&socket, &["python3", "-c", server]).await;
    let list = json!({"method":"io.github.rektide.MCP.ListTools"});
    let error = call(&mut peer, list.clone()).await;
    assert_eq!(error["error"], "io.github.rektide.MCP.BridgeError");
    assert!(error["parameters"]["message"].as_str().unwrap().contains("timed out"));
    let retry = call(&mut peer, list).await;
    assert!(retry["parameters"]["message"].as_str().unwrap().contains("unavailable"));
}
