//! End-to-end process test for `anyremote-windows-host` multi-client online pairing,
//! single-file pairing bundle connection, `host-status.json` live publication,
//! selective live client revocation via `FindFirstChangeNotificationW`, and signal shutdown.
#![cfg(windows)]

use anyremote_session::{
    Command, ControlRequest, Identity, ImportedCredential, RequestId, ServerEvent, ServerTrust,
    connect, pair_online, pairing::unix_now_ms, read_message, write_message,
};
use serde::Deserialize;
use std::{
    fs,
    io::{BufRead, BufReader},
    net::SocketAddr,
    path::{Path, PathBuf},
    process::{Command as ProcessCommand, Stdio},
    time::{Duration, Instant},
};

struct TestDir(PathBuf);

impl TestDir {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!(
            "anyremote-host-e2e-{}-{}",
            std::process::id(),
            unix_now_ms()
        ));
        fs::create_dir_all(&dir).expect("create test temp dir");
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[derive(Debug, Deserialize)]
struct ReadyLine {
    event: String,
    listen: SocketAddr,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ActiveClientEntry {
    peer_id: String,
    paired_client: bool,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct HostStatusFile {
    active_clients: Vec<ActiveClientEntry>,
    host_version: Option<String>,
    host_build: Option<String>,
    protocol_version: Option<u32>,
}

fn wait_for_active_count(status_path: &Path, expected: usize) -> HostStatusFile {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Ok(bytes) = fs::read(status_path)
            && let Ok(parsed) = serde_json::from_slice::<HostStatusFile>(&bytes)
            && parsed.active_clients.len() == expected
        {
            return parsed;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for host-status.json active_clients == {expected}"
        );
        std::thread::sleep(Duration::from_millis(40));
    }
}

#[tokio::test]
async fn live_host_process_pairs_connects_multiple_clients_revokes_one_and_stops_cleanly() {
    let temp = TestDir::new();
    let state_dir = temp.path().join("state");
    fs::create_dir_all(&state_dir).expect("create state dir");

    let identity_path = temp.path().join("server.json");
    let server_identity = Identity::generate_server().expect("generate server identity");
    server_identity
        .save_atomic(&identity_path)
        .expect("save server identity");

    let launchers_path = temp.path().join("launchers.json");
    fs::write(&launchers_path, b"[]\n").expect("write launchers");

    let trust =
        ServerTrust::open_directory(server_identity, "E2E-HOST".to_owned(), state_dir.clone())
            .expect("open server trust");

    let host_exe = env!("CARGO_BIN_EXE_anyremote-windows-host");
    let mut child = ProcessCommand::new(host_exe)
        .args([
            "--listen",
            "127.0.0.1:0",
            "--allow-app-search",
            "--identity",
        ])
        .arg(&identity_path)
        .arg("--launchers")
        .arg(&launchers_path)
        .arg("--state-directory")
        .arg(&state_dir)
        .args(["--server-name", "E2E-HOST"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn anyremote-windows-host");

    let stdout = child.stdout.take().expect("child stdout");
    let mut stderr = child.stderr.take().expect("child stderr");
    let ready: ReadyLine = tokio::task::spawn_blocking(move || {
        let mut reader = BufReader::new(stdout);
        let mut line = String::new();
        reader.read_line(&mut line).expect("read ready line");
        if line.trim().is_empty() {
            use std::io::Read as _;
            let mut err_text = String::new();
            let _ = stderr.read_to_string(&mut err_text);
            panic!("host exited before ready: {err_text}");
        }
        serde_json::from_str(&line).expect("parse ready JSON")
    })
    .await
    .expect("join ready reader");
    assert_eq!(ready.event, "ready");
    let listen_addr = ready.listen;

    // 1. Online 12-char one-time pairing code handshake for Laptop-A
    let issued = trust
        .issue_pairing_code(Duration::from_secs(120))
        .expect("issue pairing code");
    let paired_a = pair_online(
        listen_addr,
        &issued.code,
        Some(trust.server_fingerprint()),
        "Laptop-A",
    )
    .await
    .expect("online pairing for Laptop-A");
    assert_eq!(paired_a.server_name, "E2E-HOST");

    // 2. Exported single-file `.anyremote.json` pairing bundle for Laptop-B
    let (client_b_record, bundle_b) = trust
        .issue_pairing_bundle("Laptop-B", vec![listen_addr.to_string()])
        .expect("issue bundle for Laptop-B");
    let bundle_path = temp.path().join("E2E-HOST.anyremote.json");
    bundle_b.save_atomic(&bundle_path).expect("save bundle");
    let ImportedCredential::Bundle(loaded_bundle_b) =
        ImportedCredential::load(&bundle_path).expect("load bundle")
    else {
        panic!("expected bundle");
    };

    let clients_listed = trust.list_clients().expect("list clients");
    assert_eq!(clients_listed.len(), 2);
    let client_a_record = clients_listed
        .iter()
        .find(|c| c.name == "Laptop-A")
        .expect("Laptop-A authorized");

    // 3. Connect BOTH clients concurrently over QUIC (`anyremote-v4`)
    let mut link_a = connect(listen_addr, &paired_a.identity)
        .await
        .expect("connect Client A");
    let welcome_a: ServerEvent = read_message(&mut link_a.control.recv)
        .await
        .expect("welcome A");
    assert!(matches!(
        welcome_a,
        ServerEvent::Welcome {
            version,
            host_version: Some(ref ver),
            host_build: Some(ref build),
            ..
        } if version == anyremote_session::PROTOCOL_VERSION
            && ver == env!("CARGO_PKG_VERSION")
            && !build.is_empty()
    ));

    let mut link_b = connect(listen_addr, &loaded_bundle_b.identity)
        .await
        .expect("connect Client B");
    let welcome_b: ServerEvent = read_message(&mut link_b.control.recv)
        .await
        .expect("welcome B");
    assert!(matches!(
        welcome_b,
        ServerEvent::Welcome {
            client_identity: true,
            ..
        }
    ));

    // Client B reports its hostname over the control channel; host persists it on disk.
    let identify_req = anyremote_session::ControlRequest {
        id: anyremote_session::RequestId::new(1).expect("nonzero request id"),
        command: anyremote_session::Command::IdentifyClient {
            name: "WSH-SURFACE".to_owned(),
        },
    };
    anyremote_session::write_message(&mut link_b.control.send, &identify_req)
        .await
        .expect("send IdentifyClient");
    let identify_deadline = Instant::now() + Duration::from_secs(5);
    loop {
        assert!(
            Instant::now() < identify_deadline,
            "timed out waiting for ClientIdentified"
        );
        let event: ServerEvent = read_message(&mut link_b.control.recv)
            .await
            .expect("read control event on B");
        if matches!(
            event,
            ServerEvent::ClientIdentified { request_id } if request_id == identify_req.id
        ) {
            break;
        }
    }
    let updated_clients = trust.list_clients().expect("reload clients after identify");
    let updated_b = updated_clients
        .iter()
        .find(|c| c.id == client_b_record.id)
        .expect("client B still authorized");
    assert_eq!(updated_b.name, "WSH-SURFACE");

    let status_file = state_dir.join("host-status.json");
    let live_status = wait_for_active_count(&status_file, 2);
    assert_eq!(
        live_status.host_version.as_deref(),
        Some(env!("CARGO_PKG_VERSION"))
    );
    assert!(live_status.host_build.is_some());
    assert_eq!(
        live_status.protocol_version,
        Some(anyremote_session::PROTOCOL_VERSION)
    );
    assert!(live_status.active_clients.iter().all(|c| c.paired_client));
    assert!(
        live_status
            .active_clients
            .iter()
            .any(|c| c.peer_id == client_a_record.fingerprint)
    );
    assert!(
        live_status
            .active_clients
            .iter()
            .any(|c| c.peer_id == client_b_record.fingerprint)
    );

    // 4. Revoke Laptop-A on disk; FindFirstChangeNotificationW must immediately drop A while keeping B alive!
    assert!(
        trust
            .revoke_client(&client_a_record.id)
            .expect("revoke Laptop-A")
    );

    let drain_until_closed = async {
        while read_message::<_, ServerEvent>(&mut link_a.control.recv)
            .await
            .is_ok()
        {}
    };
    tokio::time::timeout(Duration::from_secs(5), drain_until_closed)
        .await
        .expect("expected Laptop-A connection to terminate immediately upon revocation");

    let after_revoke_status = wait_for_active_count(&status_file, 1);
    assert_eq!(
        after_revoke_status.active_clients[0].peer_id,
        client_b_record.fingerprint
    );

    // Verify Laptop-B is still alive and responsive!
    let req_id = RequestId::new(1).expect("request id 1");
    write_message(
        &mut link_b.control.send,
        &ControlRequest {
            id: req_id,
            command: Command::ListWindows,
        },
    )
    .await
    .expect("send ListWindows on Laptop-B");
    let wait_reply_b = async {
        loop {
            let ev: ServerEvent = read_message(&mut link_b.control.recv)
                .await
                .expect("Laptop-B stream stayed open");
            if matches!(ev, ServerEvent::Windows { request_id, .. } if request_id == req_id) {
                break;
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(5), wait_reply_b)
        .await
        .expect("Laptop-B reply timeout");

    // 5. Stop host cleanly via stop-host.signal
    fs::write(state_dir.join("stop-host.signal"), b"stop").expect("write stop signal");
    let exit = tokio::task::spawn_blocking(move || child.wait().expect("wait host exit"))
        .await
        .expect("join wait");
    assert!(
        exit.success(),
        "expected clean 0 exit from stop-host.signal"
    );
    assert!(
        !status_file.exists(),
        "host-status.json must be cleaned up on exit"
    );
}
