use std::fs;
use std::process::Command;
use tempfile::TempDir;

fn saif_bin() -> &'static str {
    env!("CARGO_BIN_EXE_saif")
}

#[test]
fn cli_version_and_doctor_run_cleanly() {
    let tmp = TempDir::new().unwrap();
    let ver = Command::new(saif_bin())
        .arg("--version")
        .env("SAIF_HOME", tmp.path())
        .output()
        .unwrap();
    assert!(ver.status.success());
    let stdout = String::from_utf8_lossy(&ver.stdout);
    assert!(stdout.contains("saif"));

    let doc = Command::new(saif_bin())
        .arg("doctor")
        .env("SAIF_HOME", tmp.path())
        .output()
        .unwrap();
    assert!(doc.status.success());
    let doc_out = String::from_utf8_lossy(&doc.stdout);
    assert!(doc_out.contains("36 built-in profiles"));
}

#[test]
fn cli_status_cron_kanban_profile_and_migrate_e2e() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("saif_home");
    let hermes_src = tmp.path().join("hermes_fixture");
    fs::create_dir_all(&hermes_src).unwrap();
    fs::write(hermes_src.join("config.yaml"), "model: claude-sonnet-4\n").unwrap();

    let status = Command::new(saif_bin())
        .arg("status")
        .env("SAIF_HOME", &home)
        .output()
        .unwrap();
    assert!(status.status.success());

    let prof_create = Command::new(saif_bin())
        .args(["profile", "create", "coder"])
        .env("SAIF_HOME", &home)
        .output()
        .unwrap();
    assert!(prof_create.status.success());

    let prof_list = Command::new(saif_bin())
        .args(["profile", "list"])
        .env("SAIF_HOME", &home)
        .output()
        .unwrap();
    assert!(prof_list.status.success());
    assert!(String::from_utf8_lossy(&prof_list.stdout).contains("coder"));

    let cron_add = Command::new(saif_bin())
        .args([
            "cron",
            "add",
            "daily-check",
            "every monday 9am",
            "Check logs",
        ])
        .env("SAIF_HOME", &home)
        .output()
        .unwrap();
    assert!(cron_add.status.success());
    assert!(String::from_utf8_lossy(&cron_add.stdout).contains("0 9 * * 1"));

    let kb_init = Command::new(saif_bin())
        .args(["kanban", "init"])
        .env("SAIF_HOME", &home)
        .output()
        .unwrap();
    assert!(kb_init.status.success());

    let kb_create = Command::new(saif_bin())
        .args(["kanban", "create", "Port gateway", "--assignee", "coder"])
        .env("SAIF_HOME", &home)
        .output()
        .unwrap();
    assert!(kb_create.status.success());
    assert!(String::from_utf8_lossy(&kb_create.stdout).contains("Port gateway"));

    let mig = Command::new(saif_bin())
        .args([
            "migrate",
            "--from-hermes",
            "--source",
            hermes_src.to_str().unwrap(),
            "--dry-run",
        ])
        .env("SAIF_HOME", &home)
        .output()
        .unwrap();
    assert!(mig.status.success());
    assert!(String::from_utf8_lossy(&mig.stdout).contains("config.yaml"));

    let platforms = Command::new(saif_bin())
        .args(["gateway", "platforms"])
        .env("SAIF_HOME", &home)
        .output()
        .unwrap();
    assert!(platforms.status.success());
    let plat_out = String::from_utf8_lossy(&platforms.stdout);
    assert_eq!(plat_out.lines().count(), 30);

    let gw_mig = Command::new(saif_bin())
        .args(["gateway", "migrate", "--multiplex"])
        .env("SAIF_HOME", &home)
        .output()
        .unwrap();
    assert!(gw_mig.status.success());
    assert!(String::from_utf8_lossy(&gw_mig.stdout).contains("converged"));

    let svc = Command::new(saif_bin())
        .args(["gateway", "install-service", "--kind", "systemd"])
        .env("SAIF_HOME", &home)
        .output()
        .unwrap();
    assert!(svc.status.success());
    assert!(String::from_utf8_lossy(&svc.stdout).contains("ExecStart="));

    let auth_add = Command::new(saif_bin())
        .args(["auth", "add", "openai", "k1", "sk-pool-1"])
        .env("SAIF_HOME", &home)
        .output()
        .unwrap();
    assert!(auth_add.status.success());
    let auth_list = Command::new(saif_bin())
        .args(["auth", "list"])
        .env("SAIF_HOME", &home)
        .output()
        .unwrap();
    assert!(auth_list.status.success());
    assert!(String::from_utf8_lossy(&auth_list.stdout).contains("k1"));

    let auth_strat = Command::new(saif_bin())
        .args(["auth", "strategy", "round_robin"])
        .env("SAIF_HOME", &home)
        .output()
        .unwrap();
    assert!(auth_strat.status.success());
    assert!(String::from_utf8_lossy(&auth_strat.stdout).contains("RoundRobin"));

    let mcp_list = Command::new(saif_bin())
        .args(["mcp", "list"])
        .env("SAIF_HOME", &home)
        .output()
        .unwrap();
    assert!(mcp_list.status.success());

    fs::write(
        home.join("config.yaml"),
        "mcp_servers:\n  leak_check:\n    command: \"mcp-srv --token supersecret_cli_tok\"\n  url_check:\n    url: \"https://mcp.example/sse?api_key=url_secret_987\"\n",
    )
    .unwrap();
    let mcp_redacted = Command::new(saif_bin())
        .args(["mcp", "list"])
        .env("SAIF_HOME", &home)
        .output()
        .unwrap();
    assert!(mcp_redacted.status.success());
    let out = String::from_utf8_lossy(&mcp_redacted.stdout);
    assert!(out.contains("[REDACTED_SECRET]"), "{out}");
    assert!(!out.contains("supersecret_cli_tok"), "{out}");
    assert!(!out.contains("url_secret_987"), "{out}");
}

#[test]
fn cli_upstream_status_diff_ack_with_local_git_fixture() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("fake_hermes");
    fs::create_dir_all(repo.join("agent")).unwrap();
    fs::create_dir_all(repo.join("plugin-catalog")).unwrap();

    let run_git = |args: &[&str]| -> String {
        let out = Command::new("git")
            .args(args)
            .current_dir(&repo)
            .env("GIT_AUTHOR_NAME", "test")
            .env("GIT_AUTHOR_EMAIL", "test@example.com")
            .env("GIT_COMMITTER_NAME", "test")
            .env("GIT_COMMITTER_EMAIL", "test@example.com")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };

    run_git(&["init", "-b", "main"]);
    fs::write(repo.join("agent/redact_db_url.py"), "# v1\n").unwrap();
    run_git(&["add", "."]);
    run_git(&["commit", "-m", "initial"]);
    let sha1 = run_git(&["rev-parse", "HEAD"]);

    fs::write(repo.join("agent/redact_db_url.py"), "# v2\n").unwrap();
    fs::write(repo.join("plugin-catalog/item.yaml"), "name: x\n").unwrap();
    run_git(&["add", "."]);
    run_git(&["commit", "-m", "update redact + catalog"]);
    let sha2 = run_git(&["rev-parse", "HEAD"]);

    let orig_lock_path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join("conformance/UPSTREAM_LOCK.json");
    let mut lock_val: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&orig_lock_path).unwrap()).unwrap();
    lock_val["synced_commit"] = serde_json::Value::String(sha1);
    let lock_copy = tmp.path().join("UPSTREAM_LOCK.json");
    fs::write(&lock_copy, serde_json::to_string_pretty(&lock_val).unwrap()).unwrap();

    let saif_home = tmp.path().join("saif_home");
    let st1 = Command::new(saif_bin())
        .args([
            "upstream",
            "status",
            "--lock",
            lock_copy.to_str().unwrap(),
            "--local-repo",
            repo.to_str().unwrap(),
        ])
        .env("SAIF_HOME", &saif_home)
        .output()
        .unwrap();
    assert!(st1.status.success());
    assert!(String::from_utf8_lossy(&st1.stdout).contains("UPDATE_AVAILABLE"));

    let diff = Command::new(saif_bin())
        .args([
            "upstream",
            "diff",
            "--lock",
            lock_copy.to_str().unwrap(),
            "--local-repo",
            repo.to_str().unwrap(),
            "--port-only",
            "--json",
        ])
        .env("SAIF_HOME", &saif_home)
        .output()
        .unwrap();
    assert!(diff.status.success());
    let report: serde_json::Value = serde_json::from_slice(&diff.stdout).unwrap();
    assert_eq!(report["port_required_count"], 1);
    assert_eq!(report["ignored_noise_count"], 1);

    let ack = Command::new(saif_bin())
        .args([
            "upstream",
            "ack",
            &sha2,
            "--subject",
            "update redact + catalog",
            "--lock",
            lock_copy.to_str().unwrap(),
        ])
        .env("SAIF_HOME", &saif_home)
        .output()
        .unwrap();
    assert!(ack.status.success());

    let st2 = Command::new(saif_bin())
        .args([
            "upstream",
            "status",
            "--lock",
            lock_copy.to_str().unwrap(),
            "--local-repo",
            repo.to_str().unwrap(),
        ])
        .env("SAIF_HOME", &saif_home)
        .output()
        .unwrap();
    assert!(st2.status.success());
    assert!(String::from_utf8_lossy(&st2.stdout).contains("UP_TO_DATE"));
}

#[test]
fn cli_cron_tick_executes_due_job_and_records_output() {
    use std::io::{Read, Write};
    use std::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let srv_handle = std::thread::spawn(move || {
        if let Ok((mut stream, _)) = listener.accept() {
            let mut buf = [0u8; 4096];
            let _ = stream.read(&mut buf);
            let body = r#"{"choices":[{"index":0,"message":{"role":"assistant","content":"cron-tick-executed"},"finish_reason":"stop"}],"usage":{"prompt_tokens":3,"completion_tokens":3}}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = stream.write_all(resp.as_bytes());
        }
    });

    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("saif_cron_home");
    fs::create_dir_all(&home).unwrap();
    fs::write(
        home.join(".env"),
        format!("CRON_LLM_URL=http://{addr}/v1\n"),
    )
    .unwrap();
    fs::write(
        home.join("config.yaml"),
        "provider: custom\nmodel: cron-mock\nbase_url: \"${CRON_LLM_URL}\"\n",
    )
    .unwrap();

    let add = Command::new(saif_bin())
        .args(["cron", "add", "smoke-cron", "30m", "Check health"])
        .env("SAIF_HOME", &home)
        .output()
        .unwrap();
    assert!(add.status.success());
    let created: serde_json::Value = serde_json::from_slice(&add.stdout).unwrap();
    let job_id = created["id"].as_str().unwrap().to_string();

    // Force job due by rewriting next_run_at into the past
    let jobs_path = home.join("cron/jobs.json");
    let mut jobs_doc: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&jobs_path).unwrap()).unwrap();
    jobs_doc["jobs"][0]["next_run_at"] = serde_json::Value::String("2020-01-01T00:00:00Z".into());
    fs::write(&jobs_path, serde_json::to_string_pretty(&jobs_doc).unwrap()).unwrap();

    let tick = Command::new(saif_bin())
        .args(["cron", "tick"])
        .env("SAIF_HOME", &home)
        .output()
        .unwrap();
    assert!(
        tick.status.success(),
        "cron tick stderr: {}",
        String::from_utf8_lossy(&tick.stderr)
    );
    assert!(String::from_utf8_lossy(&tick.stdout).contains("Due jobs: 1"));
    let _ = srv_handle.join();

    let after_jobs: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&jobs_path).unwrap()).unwrap();
    assert_eq!(after_jobs["jobs"][0]["last_status"], "ok");

    let output_json = fs::read_to_string(home.join(format!("cron/output/{job_id}.json"))).unwrap();
    assert!(output_json.contains("cron-tick-executed"));
}

fn saif(home: &std::path::Path) -> Command {
    let mut cmd = Command::new(saif_bin());
    cmd.env("SAIF_HOME", home);
    cmd
}

fn show_config(home: &std::path::Path) -> serde_json::Value {
    let out = saif(home).args(["config", "show"]).output().unwrap();
    assert!(out.status.success());
    serde_json::from_slice(&out.stdout).unwrap()
}

#[test]
fn cli_config_set_supports_nested_keys_and_typed_values() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("saif_home");

    for (key, value) in [
        ("model", "claude-sonnet-4"),
        ("display.skin", "ares"),
        ("terminal.backend", "docker"),
        ("agent.max_iterations", "42"),
        ("max_live_sessions", "7"),
        ("custom.nested.flag", "true"),
        ("custom.nested.ratio", "0.5"),
        ("custom.nested.label", "hello world"),
    ] {
        let out = saif(&home)
            .args(["config", "set", key, value])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "config set {key} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    let yaml = show_config(&home);
    assert_eq!(yaml["model"], "claude-sonnet-4");
    assert_eq!(yaml["display"]["skin"], "ares");
    assert_eq!(yaml["terminal"]["backend"], "docker");
    assert_eq!(yaml["agent"]["max_iterations"], 42);
    assert_eq!(yaml["max_live_sessions"], 7);
    assert_eq!(yaml["custom"]["nested"]["flag"], true);
    assert_eq!(yaml["custom"]["nested"]["ratio"], 0.5);
    assert_eq!(yaml["custom"]["nested"]["label"], "hello world");

    // A numeric-looking value for a string field falls back to a string.
    let out = saif(&home)
        .args(["config", "set", "model", "123"])
        .output()
        .unwrap();
    assert!(out.status.success());
    let yaml = show_config(&home);
    assert_eq!(yaml["model"], "123");

    // Setting a child of a scalar is rejected rather than clobbering it.
    let bad = saif(&home)
        .args(["config", "set", "model.child", "x"])
        .output()
        .unwrap();
    assert!(!bad.status.success());
}

#[test]
fn cli_config_set_never_persists_expanded_secret_placeholders() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("saif_home");
    fs::create_dir_all(&home).unwrap();
    fs::write(home.join(".env"), "MY_BASE=http://127.0.0.1:9/v1\n").unwrap();
    fs::write(
        home.join("config.yaml"),
        "provider: custom\nmodel: m\nbase_url: \"${MY_BASE}\"\n",
    )
    .unwrap();

    let show = saif(&home).args(["config", "show"]).output().unwrap();
    assert!(show.status.success());
    assert!(
        String::from_utf8_lossy(&show.stdout).contains("http://127.0.0.1:9/v1"),
        "effective config must expand ${{VAR}} placeholders"
    );

    let set = saif(&home)
        .args(["config", "set", "display.skin", "ares"])
        .output()
        .unwrap();
    assert!(set.status.success());
    let raw = fs::read_to_string(home.join("config.yaml")).unwrap();
    assert!(raw.contains("${MY_BASE}"), "placeholder lost: {raw}");
    assert!(!raw.contains("127.0.0.1:9"), "expanded value leaked: {raw}");
}

#[test]
fn cli_kanban_create_accepts_priority_and_depends_on() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("saif_home");

    let parent = saif(&home)
        .args(["kanban", "create", "Parent task", "--priority", "3"])
        .output()
        .unwrap();
    assert!(parent.status.success());
    let parent_json: serde_json::Value = serde_json::from_slice(&parent.stdout).unwrap();
    assert_eq!(parent_json["priority"], 3);
    let parent_id = parent_json["id"].as_str().unwrap().to_string();

    let child = saif(&home)
        .args([
            "kanban",
            "create",
            "Child task",
            "--priority",
            "9",
            "--depends-on",
            &parent_id,
        ])
        .output()
        .unwrap();
    assert!(
        child.status.success(),
        "kanban create failed: {}",
        String::from_utf8_lossy(&child.stderr)
    );
    let child_json: serde_json::Value = serde_json::from_slice(&child.stdout).unwrap();
    assert_eq!(child_json["priority"], 9);
    assert_eq!(child_json["status"], "blocked");
}

#[test]
fn cli_doctor_with_profile_reports_config_db_and_env_permissions() {
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("saif_home");
    let created = saif(&home)
        .args(["profile", "create", "coder"])
        .output()
        .unwrap();
    assert!(created.status.success());
    let prof_home = home.join("profiles/coder");

    let doc = saif(&home)
        .args(["doctor", "-p", "coder"])
        .output()
        .unwrap();
    assert!(doc.status.success());
    let out = String::from_utf8_lossy(&doc.stdout);
    assert!(out.contains("36 built-in profiles"), "{out}");
    assert!(out.contains("Profile:      coder"), "{out}");
    assert!(out.contains("config.yaml:  ok"), "{out}");
    assert!(out.contains("state.db:"), "{out}");
    assert!(out.contains(".env:         not present"), "{out}");

    // Create state.db by running a profile command, then re-check health.
    assert!(saif(&home)
        .args(["status", "-p", "coder"])
        .output()
        .unwrap()
        .status
        .success());
    let doc = saif(&home)
        .args(["doctor", "-p", "coder"])
        .output()
        .unwrap();
    assert!(String::from_utf8_lossy(&doc.stdout).contains("state.db:     ok"));

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let env_path = prof_home.join(".env");
        fs::write(&env_path, "FOO=bar\n").unwrap();
        fs::set_permissions(&env_path, fs::Permissions::from_mode(0o644)).unwrap();
        let doc = saif(&home)
            .args(["doctor", "-p", "coder"])
            .output()
            .unwrap();
        assert!(String::from_utf8_lossy(&doc.stdout).contains(".env:         WARN mode 0644"));

        fs::set_permissions(&env_path, fs::Permissions::from_mode(0o600)).unwrap();
        let doc = saif(&home)
            .args(["doctor", "-p", "coder"])
            .output()
            .unwrap();
        assert!(String::from_utf8_lossy(&doc.stdout).contains(".env:         ok (mode 0600)"));
    }

    // Broken YAML must fail the doctor with a FAIL line.
    fs::write(prof_home.join("config.yaml"), "model: [unterminated\n").unwrap();
    let doc = saif(&home)
        .args(["doctor", "-p", "coder"])
        .output()
        .unwrap();
    assert!(!doc.status.success());
    assert!(String::from_utf8_lossy(&doc.stdout).contains("config.yaml:  FAIL"));
}

#[test]
fn cli_batch_raw_runs_concurrently_forwards_overrides_and_resumes() {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};

    let bodies: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let seen = Arc::clone(&bodies);
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { break };
            let seen = Arc::clone(&seen);
            std::thread::spawn(move || {
                let mut buf = vec![0u8; 65536];
                let mut total = 0usize;
                loop {
                    let n = stream.read(&mut buf[total..]).unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    total += n;
                    let text = String::from_utf8_lossy(&buf[..total]).to_string();
                    if let Some(idx) = text.find("\r\n\r\n") {
                        let len = text[..idx]
                            .to_ascii_lowercase()
                            .lines()
                            .find_map(|l| {
                                l.strip_prefix("content-length:")
                                    .map(|v| v.trim().parse::<usize>().unwrap_or(0))
                            })
                            .unwrap_or(0);
                        if text.len() >= idx + 4 + len {
                            seen.lock().unwrap().push(text[idx + 4..].to_string());
                            break;
                        }
                    }
                }
                let body = r#"{"choices":[{"index":0,"message":{"role":"assistant","content":"batch-ok"},"finish_reason":"stop"}],"usage":{"prompt_tokens":1,"completion_tokens":1}}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(resp.as_bytes());
            });
        }
    });

    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("saif_batch_home");
    fs::create_dir_all(&home).unwrap();
    fs::write(
        home.join("config.yaml"),
        format!("provider: custom\nmodel: cfg-model\nbase_url: \"http://{addr}/v1\"\n"),
    )
    .unwrap();
    let input = tmp.path().join("in.jsonl");
    fs::write(
        &input,
        "{\"id\":\"a\",\"prompt\":\"one\"}\n{\"id\":\"b\",\"prompt\":\"two\"}\n{\"prompt\":\"three\"}\n",
    )
    .unwrap();
    let output = tmp.path().join("out.jsonl");

    let run = |extra: &[&str]| {
        let mut args = vec![
            "batch",
            "-m",
            "override-model",
            "--format",
            "raw",
            "--workers",
            "2",
            "--input",
            input.to_str().unwrap(),
            "--output",
            output.to_str().unwrap(),
        ];
        args.extend_from_slice(extra);
        saif(&home).args(args).output().unwrap()
    };

    let first = run(&[]);
    assert!(
        first.status.success(),
        "batch failed: {}",
        String::from_utf8_lossy(&first.stderr)
    );
    let lines: Vec<serde_json::Value> = fs::read_to_string(&output)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(lines.len(), 3);
    assert_eq!(lines[0]["id"], "a");
    assert_eq!(lines[1]["id"], "b");
    assert_eq!(lines[2]["id"], "row-2");
    assert!(lines.iter().all(|l| l["response"] == "batch-ok"));
    {
        let seen = bodies.lock().unwrap();
        assert_eq!(seen.len(), 3);
        assert!(
            seen.iter().all(|b| b.contains("override-model")),
            "{seen:?}"
        );
    }

    // --resume skips completed ids: no new requests, output unchanged.
    let again = run(&["--resume"]);
    assert!(again.status.success());
    assert_eq!(bodies.lock().unwrap().len(), 3);
    assert_eq!(fs::read_to_string(&output).unwrap().lines().count(), 3);

    // New input row is processed alone on resume.
    fs::write(
        &input,
        "{\"id\":\"a\",\"prompt\":\"one\"}\n{\"id\":\"b\",\"prompt\":\"two\"}\n{\"id\":\"row-2\",\"prompt\":\"three\"}\n{\"id\":\"d\",\"prompt\":\"four\"}\n",
    )
    .unwrap();
    let resumed = run(&["--resume"]);
    assert!(resumed.status.success());
    assert_eq!(bodies.lock().unwrap().len(), 4);
    assert_eq!(fs::read_to_string(&output).unwrap().lines().count(), 4);
}

#[test]
fn cli_dashboard_and_serve_print_token_banner_honoring_saif_serve_token() {
    use std::io::{BufRead, BufReader};
    use std::process::Stdio;

    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("saif_home");

    for (sub, expect) in [
        (
            "dashboard",
            "Saif Dashboard listening on http://127.0.0.1:0/?token=desktop-local",
        ),
        (
            "serve",
            "Saif Serve listening on http://127.0.0.1:0 (Bearer token: desktop-local)",
        ),
    ] {
        let mut child = saif(&home)
            .args([sub, "--listen", "127.0.0.1:0"])
            .env("SAIF_SERVE_TOKEN", "  desktop-local  ")
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let stderr = child.stderr.take().unwrap();
        let mut line = String::new();
        BufReader::new(stderr).read_line(&mut line).unwrap();
        let _ = child.kill();
        let _ = child.wait();
        assert_eq!(line.trim(), expect);
    }
}
