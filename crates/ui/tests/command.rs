//! Exercise the actual binary without starting eframe or touching the user's DAW.
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};

const EXE: &str = env!("CARGO_BIN_EXE_daw");

#[test]
fn mcp_negotiates_and_reports_disconnected_studio() {
    let dir = tempfile::tempdir().unwrap();
    let mut child = Command::new(EXE)
        .arg("mcp")
        .env("DAW_HOME", dir.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let mut read = || serde_json::from_str::<Value>(&lines.next().unwrap().unwrap()).unwrap();
    writeln!(input,"{}",json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{
        "protocolVersion":"2025-11-25","capabilities":{},"clientInfo":{"name":"test","version":"1"}
    }})).unwrap();
    let init = read();
    assert_eq!(init["result"]["serverInfo"]["name"], "daw");
    writeln!(
        input,
        "{}",
        json!({"jsonrpc":"2.0","method":"notifications/initialized"})
    )
    .unwrap();
    writeln!(
        input,
        "{}",
        json!({"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}})
    )
    .unwrap();
    let list = read();
    let tools = list["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 28);
    for name in [
        "daw_notes",
        "daw_create",
        "daw_project",
        "daw_enqueue",
        "daw_dequeue",
        "daw_sync",
        "daw_vocal",
        "daw_genre",
        "daw_song",
        "daw_follow",
        "daw_apply_follow",
        "daw_audio",
        "daw_place",
        "daw_arrangement",
        "daw_mixer",
        "daw_nudge",
        "daw_tempo",
    ] {
        assert!(tools.iter().any(|t| t["name"] == name));
    }
    for name in ["daw_place", "daw_transport"] {
        let tool = tools.iter().find(|t| t["name"] == name).unwrap();
        let properties = &tool["inputSchema"]["properties"];
        assert!(properties["beat"].is_object());
        assert!(properties["tick"].is_object());
    }
    for (name, keys) in [
        (
            "daw_create",
            &[
                "language",
                "steps",
                "dry_run",
                "variation",
                "negative_prompt",
            ][..],
        ),
        (
            "daw_audio",
            &[
                "mode",
                "clip",
                "anchor_ms",
                "target_tick",
                "peak_db",
                "bars",
            ][..],
        ),
    ] {
        let tool = tools.iter().find(|t| t["name"] == name).unwrap();
        for key in keys {
            assert!(
                tool["inputSchema"]["properties"][*key].is_object(),
                "{name} {key}"
            );
        }
    }
    assert!(tools.iter().any(|t| t["name"] == "daw_native_render"
        && t["inputSchema"]["properties"]["model"]["type"] == "string"));
    assert!(tools.iter().any(|t| t["name"] == "daw_native_cancel"));
    assert!(tools.iter().any(|t| t["name"] == "ace_generate"
        && t["inputSchema"]["properties"]["caption"]["type"] == "string"));
    writeln!(input,"{}",json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"daw_status","arguments":{}}})).unwrap();
    assert_eq!(read()["result"]["isError"], true);
    drop(input);
    assert!(child.wait().unwrap().success());
}

#[test]
fn configs_reference_this_binary_and_the_correct_transport() {
    let root = tempfile::tempdir().unwrap();
    for name in ["codex", "claude", "opencode", "dsh"] {
        let result = Command::new(EXE)
            .args(["config", name])
            .env("DAW_HOME", root.path())
            .output()
            .unwrap();
        assert!(result.status.success());
        let text = String::from_utf8(result.stdout).unwrap();
        assert!(text.contains("DAW_HOME") && text.contains("mcp"));
        let quoted_exe =
            serde_json::to_string(&std::env::current_dir().unwrap().join(EXE)).unwrap();
        assert!(text.contains(&quoted_exe));
        match name {
            "codex" => assert!(text.starts_with("[mcp_servers.daw]")),
            "claude" => assert_eq!(
                serde_json::from_str::<Value>(&text).unwrap()["mcpServers"]["daw"]["type"],
                "stdio"
            ),
            "opencode" => assert_eq!(
                serde_json::from_str::<Value>(&text).unwrap()["mcp"]["daw"]["type"],
                "local"
            ),
            "dsh" => assert!(
                text.contains("@deepseek-ai/dsh-mcp-client") && text.contains("transport: stdio")
            ),
            _ => unreachable!(),
        }
    }
}

#[test]
fn catalog_and_invalid_offline_import_need_no_gui_or_network() {
    let dir = tempfile::tempdir().unwrap();
    let run = |args: &[&str]| {
        Command::new(EXE)
            .env("DAW_HOME", dir.path())
            .arg("model")
            .args(args)
            .output()
            .unwrap()
    };
    let list = run(&["list"]);
    assert!(list.status.success());
    let json: Value = serde_json::from_slice(&list.stdout).unwrap();
    let models = json["models"].as_array().unwrap();
    assert!(models.iter().all(|m| m["installed"] == false));
    assert!(
        models
            .iter()
            .any(|m| m["id"] == "melody" && m["engine"] == "Rust")
    );
    assert!(models.iter().any(|m| m["id"] == "flash-q4"));
    let file = dir.path().join("broken.gguf");
    std::fs::write(&file, b"broken").unwrap();
    assert!(
        !run(&["install", "flash-q4", "--file", file.to_str().unwrap()])
            .status
            .success()
    );
    assert!(!run(&["verify", "flash-q4"]).status.success());
    assert!(!run(&["run", "melody"]).status.success());
    assert_eq!(
        std::fs::read_dir(dir.path().join("models"))
            .unwrap()
            .count(),
        0
    );
    assert!(!dir.path().join("audio").exists());
}

#[test]
fn cli_rejects_ambiguous_music_requests_before_connecting() {
    let root = tempfile::tempdir().unwrap();
    for args in [
        &["ctl", "place", "--bar", "1"][..],
        &[
            "ctl",
            "place",
            "--bar",
            "1",
            "--pattern",
            "1",
            "--tick",
            "960",
        ],
        &["ctl", "transport", "song", "--beat", "0"],
        &["ctl", "nudge", "--lane", "1", "--start-ticks", "7"],
        &[
            "ctl",
            "nudge",
            "--lane",
            "1",
            "--start-ticks",
            "7",
            "--ms",
            "1",
            "--ticks",
            "2",
        ],
        &[
            "ctl",
            "place",
            "--bar",
            "1",
            "--pattern",
            "1",
            "--name",
            "test.wav",
        ],
        &["ctl", "create", "music", "--seconds", "4", "--bars", "2"],
    ] {
        let result = Command::new(EXE)
            .env("DAW_HOME", root.path())
            .args(args)
            .output()
            .unwrap();
        assert_eq!(result.status.code(), Some(2), "{args:?}");
    }
    assert!(root.path().read_dir().unwrap().next().is_none());
}

#[test]
fn offline_analysis_and_alignment_do_not_require_weights_or_a_device() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("test.wav");
    std::fs::write(&file, include_bytes!("../assets/Orbit.wav")).unwrap();
    let call = |mode: &str, options: &[&str]| {
        let output = Command::new(EXE)
            .env("DAW_HOME", dir.path())
            .args(["model", "audio", mode, "--input"])
            .arg(&file)
            .args(options)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice::<Value>(&output.stdout).unwrap()
    };
    let report = call("inspect", &[]);
    assert_eq!(report["before"]["frames"], 88_200);
    assert!(!dir.path().join("audio").exists());
    let aligned = call(
        "align",
        &["--anchor-ms", "100", "--target-tick", "960", "--bpm", "120"],
    );
    assert_eq!(aligned["after"]["frames"], 105_840);
    let looped = call("loop", &["--bars", "1", "--bpm", "174.2"]);
    assert_eq!(looped["after"]["frames"], 60_758);
    assert_ne!(aligned["file"], looped["file"]);
    assert!(std::fs::read(&file).unwrap().as_slice() == include_bytes!("../assets/Orbit.wav"));
    assert!(!dir.path().join("models").exists());
}

#[test]
fn editable_genre_project_preview_create_reopen_and_no_clobber() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("beat.daw");
    let run = || {
        let mut cmd = Command::new(EXE);
        cmd.env("DAW_HOME", dir.path())
            .args(["genre", "montagem", "--bars", "4", "--bpm", "142"]);
        cmd
    };
    let plan = run().output().unwrap();
    assert!(plan.status.success());
    assert_eq!(
        serde_json::from_slice::<Value>(&plan.stdout).unwrap()["bpm"],
        142
    );
    assert!(!file.exists());
    assert!(
        run()
            .arg("--output")
            .arg(&file)
            .output()
            .unwrap()
            .status
            .success()
    );
    let bytes = std::fs::read(&file).unwrap();
    assert!(
        !run()
            .arg("--output")
            .arg(&file)
            .output()
            .unwrap()
            .status
            .success()
    );
    assert_eq!(std::fs::read(&file).unwrap(), bytes);
    let wav = dir.path().join("test.wav");
    let export = Command::new(EXE)
        .env("DAW_HOME", dir.path())
        .arg("export")
        .arg(&file)
        .arg("--output")
        .arg(&wav)
        .output()
        .unwrap();
    assert!(
        export.status.success(),
        "{}",
        String::from_utf8_lossy(&export.stderr)
    );
    let report: Value = serde_json::from_slice(&export.stdout).unwrap();
    let peak = report["result"]["mix"]["peak_dbfs"].as_f64().unwrap();
    assert!((-20.0..0.0).contains(&peak));
}

#[test]
fn full_song_preview_is_offline_and_cannot_overwrite_a_project() {
    let dir = tempfile::tempdir().unwrap();
    let run = |args: &[&str]| {
        Command::new(EXE)
            .env("DAW_HOME", dir.path())
            .args(args)
            .output()
            .unwrap()
    };
    let preview = run(&[
        "song",
        "liquid-dnb",
        "--voice",
        "ja",
        "--harmony",
        "--neural",
    ]);
    assert!(preview.status.success());
    let json: Value = serde_json::from_slice(&preview.stdout).unwrap();
    assert_eq!(json["singer_installed"], false);
    assert_eq!(json["bpm"], 172);
    assert_eq!(json["lanes"].as_array().unwrap().len(), 9);
    assert_eq!(json["needs_lyrics"], true);
    assert_eq!(json["score"], "");
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    for args in [
        &["song", "lofi", "--harmony"][..],
        &["song", "lofi", "--voice", "ru", "--lyrics", "bad"],
        &["song", "lofi", "--bpm", "55"],
        &["song", "synthwave", "--bars", "0"],
    ] {
        assert!(!run(args).status.success());
    }
    let path = dir.path().join("song.daw");
    std::fs::write(&path, b"existing").unwrap();
    assert!(
        !run(&["song", "lofi", "--output", path.to_str().unwrap()])
            .status
            .success()
    );
    assert_eq!(std::fs::read(path).unwrap(), b"existing");
}

#[test]
fn original_lyrics_from_loopback_retry_a_repetitive_draft() {
    use std::{io::Read, net::TcpListener};
    let dir = tempfile::tempdir().unwrap();
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = server.local_addr().unwrap().port();
    let words = "[Свет energy=36]\nЯ вижу маяк\nТы видишь волну\nСквозь тихий туман\nЯ снова плыву\n[Ветер bars=3]\n[Парус energy=91]\nШумит океан\nНад морем заря\nДержи мою нить\nНе бойся огня\nМы рядом с тобой";
    let peer = std::thread::spawn(move || {
        for (i, lyric) in [["Эхо"; 12].join("\n"), words.to_owned()]
            .iter()
            .enumerate()
        {
            let (mut client, _) = server.accept().unwrap();
            let mut reader = BufReader::new(&client);
            let mut n = 0;
            for header in reader.by_ref().lines() {
                let h = header.unwrap().to_lowercase();
                if h.is_empty() {
                    break;
                }
                if let Some(len) = h.strip_prefix("content-length: ") {
                    n = len.parse().unwrap();
                }
            }
            let mut data = vec![0; n];
            reader.read_exact(&mut data).unwrap();
            let body: Value = serde_json::from_slice(&data).unwrap();
            assert_eq!(body["model"], "mock");
            assert_eq!(body["messages"].as_array().unwrap().len(), 2 + i);
            let reply = json!({"choices":[{"message":{"content":lyric},"finish_reason":"stop"}]})
                .to_string();
            write!(client,"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",reply.len(),reply).unwrap();
        }
    });
    let result = Command::new(EXE)
        .env("DAW_HOME", dir.path())
        .env("DAW_WRITER_PORT", port.to_string())
        .env("DAW_WRITER_MODEL", "mock")
        .args([
            "song",
            "synthwave",
            "--voice",
            "ru",
            "--brief",
            "Песня о море",
            "--harmony",
        ])
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let report: Value = serde_json::from_slice(&result.stdout).unwrap();
    assert_eq!(report["lyrics"], words);
    assert_eq!(report["vocal_entries"].as_array().unwrap().len(), 9);
    assert_eq!(report["sections"][1]["bars"], 3);
    peer.join().unwrap();
}

#[test]
fn english_contractions_and_utf8_sheet_from_file() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("models")).unwrap();
    std::fs::write(
        dir.path().join("models/cmudict.dict"),
        "i'll AY1 L\ndon't D OW1 N T\n",
    )
    .unwrap();
    let input = dir.path().join("verse.txt");
    std::fs::write(&input, "[Test energy=99]\nI'll\ndon’t").unwrap();
    let reply = Command::new(EXE)
        .env("DAW_HOME", dir.path())
        .args(["song", "lofi", "--voice", "en", "--lyrics-file"])
        .arg(input)
        .output()
        .unwrap();
    assert!(
        reply.status.success(),
        "{}",
        String::from_utf8_lossy(&reply.stderr)
    );
    let report: Value = serde_json::from_slice(&reply.stdout).unwrap();
    assert_eq!(report["sections"][0]["harmony"], false);
    assert!(report["score"].as_str().unwrap().contains("don't=d-ow-n-t"));
}
