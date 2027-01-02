use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use std::io::Write;
use std::process::{Command, Stdio};

fn exchange(parts: &[&[u8]]) -> Vec<Value> {
    let mut child = Command::new(env!("CARGO_BIN_EXE_cadre-runtime"))
        .arg("serve")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    for part in parts {
        child.stdin.as_mut().unwrap().write_all(part).unwrap();
    }
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success());
    String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

fn request(id: u32, method: &str, params: Value) -> String {
    format!(
        "{}\n",
        json!({"kind":"request","id":id,"method":method,"params":params})
    )
}

#[test]
fn host_only_sessions_do_not_authorize_native_operations() {
    let input = request(1, "runtime.hello", json!({"protocolVersion":4}))
        + &request(2, "sandbox.verify", json!({}))
        + &request(3, "sandbox.exec", json!({"launch":{"program":"ungranted"}}))
        + &request(
            4,
            "workspace.apply",
            json!({"operation":{"action":"inspect"}}),
        )
        + &request(5, "runtime.close", json!({}));
    let frames = exchange(&[input.as_bytes()]);
    let capabilities = frames[0]["result"]["capabilities"].as_array().unwrap();
    assert!(capabilities.contains(&json!("tasks")));
    for capability in ["workspace", "sandbox", "acp"] {
        assert!(!capabilities.contains(&json!(capability)));
    }
    for frame in &frames[1..4] {
        assert_eq!(frame["error"]["code"], "NOT_AUTHORIZED");
    }
    assert_eq!(frames[4]["kind"], "ok");
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
#[test]
fn unavailable_confinement_is_rejected_before_accepting_a_host_only_hello() {
    use cadre_runtime::execution::{Policy, Sandbox};
    use cadre_runtime::workspace::Workspace;
    use std::io::ErrorKind;

    let root = std::env::current_dir().unwrap();
    let policy = Policy {
        root: root.clone(),
        writable: true,
        ..Policy::default()
    };
    assert_eq!(
        Sandbox::new(policy.clone()).err().unwrap().kind(),
        ErrorKind::Unsupported
    );
    assert_eq!(
        Workspace::new(root.clone(), policy).err().unwrap().kind(),
        ErrorKind::Unsupported
    );

    let input = request(
        1,
        "runtime.hello",
        json!({"protocolVersion":4,"policy":{"root":root}}),
    ) + &request(
        2,
        "runtime.hello",
        json!({"protocolVersion":4,"repository":root}),
    ) + &request(3, "runtime.hello", json!({"protocolVersion":4}))
        + &request(4, "runtime.close", json!({}));
    let frames = exchange(&[input.as_bytes()]);
    assert_eq!(frames[0]["error"]["code"], "UNSUPPORTED_PLATFORM");
    assert_eq!(frames[1]["error"]["code"], "UNSUPPORTED_PLATFORM");
    assert_eq!(frames[2]["kind"], "ok");
}

#[test]
fn split_and_coalesced_requests_have_one_ordered_stream() {
    let hello = request(1, "runtime.hello", json!({"protocolVersion":4}));
    let start = request(
        2,
        "graph.start",
        json!({"priority":0,"tasks":[{"id":"a\nλ","dependencies":[]}]}),
    );
    let respond = request(
        3,
        "graph.respond",
        json!({"handleId":1,"invocation":1,"error":null}),
    );
    let late = request(
        4,
        "graph.respond",
        json!({"handleId":1,"invocation":1,"error":null}),
    );
    let input = hello + &start + &respond + &late + &request(5, "runtime.close", json!({}));
    let (a, b) = input.as_bytes().split_at(input.find('λ').unwrap() + 1);
    let frames = exchange(&[a, b]);
    assert_eq!(frames.len(), 7);
    assert_eq!(frames[0]["result"]["maxFrameBytes"], 65536);
    assert_eq!(frames[1]["result"]["handleId"], 1);
    assert_eq!(
        frames[2],
        json!({"kind":"event","handleId":1,"seq":1,"event":{"type":"invoke","invocation":1,"completion":"native","bindings":{},"task":"a\nλ","callback":"a\nλ"}})
    );
    assert_eq!(frames[3], json!({"kind":"ok","id":3,"result":{}}));
    assert_eq!(frames[4]["seq"], 2);
    assert_eq!(frames[4]["event"]["outcome"]["status"], "completed");
    assert_eq!(frames[5]["kind"], "err");
    assert_eq!(frames[6]["id"], 5);
}

fn building() -> String {
    request(1, "runtime.hello", json!({"protocolVersion":4}))
        + &request(
            2,
            "graph.start",
            json!({"priority":0,"tasks":[
                {"id":"source","dependencies":[]},
                {"id":"group","dependencies":["source"],"expand":true}
            ]}),
        )
        + &request(3, "graph.respond", json!({"handleId":1,"invocation":1}))
}

#[test]
fn runtime_enforces_loop_bound_even_when_host_requests_another_segment() {
    let input = request(1, "runtime.hello", json!({"protocolVersion":4}))
        + &request(
            2,
            "graph.start",
            json!({"priority":0,"tasks":[
                {"id":"repeat","dependencies":[],"control":{"kind":"loop","maxIterations":1,
                 "requireConvergence":false,"recover":false}}
            ]}),
        )
        + &request(
            3,
            "graph.built",
            json!({"handleId":1,"expansion":"repeat","childScope":1,"decision":"run","tasks":[]}),
        )
        + &request(
            4,
            "graph.built",
            json!({"handleId":1,"expansion":"repeat","childScope":1,"decision":"exhausted","tasks":[]}),
        )
        + &request(
            5,
            "graph.built",
            json!({"handleId":1,"expansion":"repeat","childScope":2,"decision":"run",
            "tasks":[{"id":"never","dependencies":[]}]}),
        )
        + &request(
            6,
            "graph.start",
            json!({"priority":0,"tasks":[{"id":"other","dependencies":[]}]}),
        )
        + &request(7, "runtime.close", json!({}));
    let frames = exchange(&[input.as_bytes()]);
    assert_eq!(frames[2]["event"]["type"], "decide");
    assert_eq!(frames[4]["event"]["previous"], json!({}));
    assert_eq!(frames[4]["event"]["atLimit"], true);
    assert_eq!(frames[5]["error"]["message"], "unexpected child scope");
    assert_eq!(frames[7]["event"]["outcome"]["status"], "failed");
    assert_eq!(frames[9]["event"]["callback"], "other");
}

#[test]
fn malformed_generated_tasks_fail_only_the_building_run() {
    let other = json!({"priority":0,"tasks":[{"id":"other","dependencies":[]}]});
    for mut child in [
        json!({"weight":-1}),
        json!({"weight":1.5}),
        json!({"weight":4294967296_u64}),
        json!({"retry":{"infrastructure":4294967296_u64,"corrections":0,"delayMs":0}}),
        json!({"retry":{"infrastructure":0,"corrections":-1,"delayMs":0}}),
        json!({"retry":{"infrastructure":0,"corrections":0,"delayMs":0.5}}),
    ] {
        child["id"] = json!("bad");
        child["dependencies"] = json!([]);
        let input = building()
            + &request(4, "graph.start", other.clone())
            + &request(
                5,
                "graph.built",
                json!({"handleId":1,"expansion":"group","tasks":[
                    {"id":"good","dependencies":[]}, child
                ]}),
            )
            + &request(6, "graph.respond", json!({"handleId":2,"invocation":2}))
            + &request(7, "graph.start", other.clone())
            + &request(8, "graph.respond", json!({"handleId":3,"invocation":3}))
            + &request(9, "runtime.close", json!({}));
        let frames = exchange(&[input.as_bytes()]);
        assert_eq!(
            frames[7],
            json!({"kind":"ok","id":5,"result":{}}),
            "{child}"
        );
        assert_eq!(frames[8]["handleId"], 1);
        assert_eq!(frames[8]["event"]["outcome"]["status"], "failed");
        assert_eq!(frames[8]["event"]["outcome"]["builder"], "group");
        for (index, run) in [(10, 2), (14, 3)] {
            assert_eq!(frames[index]["handleId"], run);
            assert_eq!(frames[index]["event"]["outcome"]["status"], "completed");
        }
        assert_eq!(frames.len(), 16);
    }
}

#[test]
fn malformed_or_misrouted_build_replies_do_not_consume_the_expansion() {
    let input = building()
        + &request(
            4,
            "graph.built",
            json!({"handleId":1,"expansion":"group","tasks":null}),
        )
        + &request(
            5,
            "graph.built",
            json!({"handleId":1,"expansion":"wrong","tasks":[{"weight":-1}]}),
        )
        + &request(
            6,
            "graph.built",
            json!({"handleId":1,"expansion":"group","tasks":[{"id":"child","dependencies":[]}]}),
        )
        + &request(7, "runtime.close", json!({}));
    let frames = exchange(&[input.as_bytes()]);
    assert_eq!(frames[5]["error"]["code"], "INVALID_REQUEST");
    assert_eq!(frames[6]["error"]["code"], "REJECTED");
    assert_eq!(frames[7]["kind"], "ok");
    assert_eq!(frames[8]["event"]["callback"], "child");
}

#[test]
fn preflight_and_dispatch_share_ranking_without_consuming_capacity() {
    let tasks = json!([
        {"id":"small","dependencies":[],"lane":"work","weight":2},
        {"id":"long","dependencies":[],"lane":"work","weight":1},
        {"id":"build","dependencies":["long"],"lane":"work","weight":9},
        {"id":"git","dependencies":[],"lane":"git"}
    ]);
    let input = request(
        1,
        "runtime.hello",
        json!({"protocolVersion":4,"lanes":{"work":1,"git":1}}),
    ) + &request(2, "graph.plan", json!({"tasks":tasks}))
        + &request(3, "graph.start", json!({"tasks":tasks,"priority":0}))
        + &request(4, "runtime.close", json!({}));
    let frames = exchange(&[input.as_bytes()]);
    assert_eq!(
        frames[1]["result"]["plan"]["tails"],
        json!({"long":10,"build":9,"small":2,"git":1})
    );
    assert_eq!(frames[2]["result"]["handleId"], 1);
    assert_eq!(frames[3]["event"]["callback"], "long");
    assert_eq!(frames[4]["event"]["callback"], "git");
    assert_eq!(frames[5]["id"], 4);
    assert_eq!(frames[6]["event"]["type"], "cancel");
    assert_eq!(frames[7]["event"]["type"], "cancel");
    assert_eq!(frames[8]["event"]["outcome"]["status"], "cancelled");
}

#[test]
fn handshake_validation_and_close() {
    let start = json!({"priority":0,"tasks":[{"id":"a","dependencies":[]}]});
    let input = request(1, "graph.start", start.clone())
        + &request(2, "runtime.hello", json!({"protocolVersion":3}))
        + &request(3, "runtime.hello", json!({"protocolVersion":4}))
        + &request(3, "graph.start", start.clone())
        + &request(4, "graph.start", start)
        + &request(5, "runtime.close", json!({}));
    let frames = exchange(&[input.as_bytes()]);
    assert_eq!(frames[0]["error"]["code"], "HELLO_REQUIRED");
    assert_eq!(frames[1]["error"]["code"], "VERSION_MISMATCH");
    assert_eq!(frames[2]["kind"], "ok");
    assert_eq!(frames[3]["kind"], "err");
    assert_eq!(frames[4]["result"]["handleId"], 1);
    assert_eq!(frames[5]["event"]["type"], "invoke");
    assert_eq!(frames[6]["id"], 5);
    assert_eq!(frames[7]["event"]["type"], "cancel");
    assert_eq!(frames[8]["event"]["outcome"]["status"], "cancelled");
}

#[test]
fn exact_frame_limit_includes_newline_and_rejects_invalid_envelopes() {
    let hello = request(1, "runtime.hello", json!({"protocolVersion":4}));
    let exact = " ".repeat(65536 - hello.len()) + &hello;
    let frames = exchange(&[b"{\"kind\":\"event\",\"id\":2}\n", exact.as_bytes()]);
    assert_eq!(frames[0]["kind"], "err");
    assert_eq!(frames[1]["kind"], "ok");
    let frames = exchange(&[b" ", exact.as_bytes()]);
    assert_eq!(frames[0]["error"]["code"], "FRAME_LIMIT");
}

#[test]
fn interrupted_or_misidentified_bulk_input_cannot_dispatch() {
    let hello = request(1, "runtime.hello", json!({"protocolVersion":4}));
    let mut start = request(
        2,
        "graph.start",
        json!({"priority":0,"tasks":[{"id":"a","dependencies":[]}]}),
    );
    start.extend(std::iter::repeat_n(' ', 65536 - start.len()));
    for (parts, reason) in [
        (1, "incomplete request transfer"),
        (2, "request transfer ID mismatch"),
    ] {
        let mut child = Command::new(env!("CARGO_BIN_EXE_cadre-runtime"))
            .arg("serve")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let stdin = child.stdin.as_mut().unwrap();
        stdin.write_all(hello.as_bytes()).unwrap();
        for (index, bytes) in start.as_bytes().chunks(32768).take(parts).enumerate() {
            writeln!(
                stdin,
                "{}",
                json!({"kind":"chunk","offset":index * 32768,
                "total":start.len(),"transfer":3,"base64":STANDARD.encode(bytes)})
            )
            .unwrap();
        }
        let output = child.wait_with_output().unwrap();
        assert!(!output.status.success());
        assert!(String::from_utf8_lossy(&output.stderr).contains(reason));
        assert!(!String::from_utf8_lossy(&output.stdout).contains("invoke"));
    }
}
