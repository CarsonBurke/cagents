//! The window's model observer reaches the daemon of the endpoint it is given.

use cagents::{
    device::{DeviceEndpoint, registry, test_support::ExistingOnlyDevice},
    model::{BootId, HostIncarnation, HostSessionId, HostSessionProof},
    terminal_ipc::{
        ClientEnvelope, ClientRequest, PROTOCOL_VERSION, ServerEnvelope, ServerMessage,
        ServerResponse, read_frame, write_frame,
    },
};
use std::{
    fs, os::unix::net::UnixListener, path::PathBuf, process::Command, thread, time::Duration,
};

/// Answer one `Connect` on `listener` with `proof`.
fn answer_connect(listener: UnixListener, proof: HostSessionProof) -> thread::JoinHandle<()> {
    thread::spawn(move || {
        let (mut peer, _) = listener.accept().unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let frame: ClientEnvelope = read_frame(&mut peer).unwrap().unwrap();
        assert!(matches!(frame.request, ClientRequest::Connect { .. }));
        write_frame(
            &mut peer,
            &ServerEnvelope {
                version: PROTOCOL_VERSION,
                request_id: Some(frame.request_id),
                proof: proof.clone(),
                message: ServerMessage::Response {
                    response: ServerResponse::Connected {
                        proof,
                        resumed: Vec::new(),
                    },
                },
            },
        )
        .unwrap();
    })
}

#[cfg(target_os = "linux")]
#[test]
fn the_model_observer_connects_to_the_endpoint_it_was_given() {
    const MARKER: &str = "CAGENTS_TEST_MODEL_OBSERVER_ENDPOINT";
    const TEST: &str = "app::workspace_model_sync::endpoint_tests::the_model_observer_connects_to_the_endpoint_it_was_given";
    let Some(root) = std::env::var_os(MARKER).map(PathBuf::from) else {
        let root = cagents::test_fixture::tempdir().unwrap();
        let child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", TEST, "--nocapture"])
            .env_clear()
            .env(MARKER, root.path())
            .env("HOME", root.path())
            .env("XDG_RUNTIME_DIR", root.path())
            .output()
            .unwrap();
        assert!(
            child.status.success() && String::from_utf8_lossy(&child.stdout).contains("1 passed"),
            "{}{}",
            String::from_utf8_lossy(&child.stdout),
            String::from_utf8_lossy(&child.stderr),
        );
        return;
    };
    // The primary is another device, whose bridge listener answers nothing.
    let (_device, remote_listener) = ExistingOnlyDevice::select(&root).unwrap();
    drop(remote_listener);
    assert!(registry().primary().is_remote());

    let local = DeviceEndpoint::LOCAL;
    let socket = local.socket_path().unwrap();
    assert_eq!(
        socket,
        cagents::terminal::ipc::local_daemon_socket_path().unwrap()
    );
    fs::create_dir_all(socket.parent().unwrap()).unwrap();
    let proof = HostSessionProof {
        host_session_id: HostSessionId::new("observer-client"),
        boot_id: BootId::new("observer-boot"),
        host_incarnation: HostIncarnation::new("observer-daemon"),
    };
    let server = answer_connect(UnixListener::bind(&socket).unwrap(), proof.clone());
    let client = super::connect_observer(local).unwrap();
    server.join().unwrap();
    assert_eq!(client.proof(), &proof);
}
