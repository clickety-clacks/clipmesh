#![cfg(target_os = "macos")]

use clipmesh_agent_core::{
    AgentCore, ObservationResult, ObservationSuppression, SessionParameters,
};
use clipmesh_agent_macos::{apply_control, MacPasteboard, OwnerControlSocket};
use std::io::{Read, Write};
use std::os::unix::{fs::PermissionsExt, net::UnixStream};
use uuid::Uuid;

#[test]
fn local_only_next_excludes_one_copy_from_the_persistent_outbox() {
    // Keep the socket path short enough for sockaddr_un even under a deep build root.
    let scratch = tempfile::tempdir_in("/tmp").unwrap();
    std::fs::set_permissions(scratch.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let state = scratch.path().join("state.sqlite");
    let mut core = AgentCore::open(&state).unwrap();
    core.start_unlocked();
    core.set_session(SessionParameters {
        self_peer_id: "fixture".into(),
        history_epoch: Uuid::new_v4(),
        clear_generation: 1,
        max_payload_bytes: 1024,
        retention_seconds: 60,
        server_time_offset_ms: 0,
    })
    .unwrap();
    core.finish_resume(1000);

    let socket = OwnerControlSocket::bind(&scratch.path().join("control")).unwrap();
    let mut client = UnixStream::connect(socket.path()).unwrap();
    client.write_all(b"local-only-next\n").unwrap();
    client.shutdown(std::net::Shutdown::Write).unwrap();
    let (stream, command) = socket.accept_command().unwrap();
    OwnerControlSocket::respond(stream, apply_control(&mut core, command).unwrap()).unwrap();
    let mut reply = String::new();
    client.read_to_string(&mut reply).unwrap();
    assert!(reply.contains("outbox_events=0"));

    let mut board = MacPasteboard::unique_for_capture().unwrap();
    let mut copy = |text: &str| {
        board
            .capture_seed_text(text, "com.example.fixture")
            .unwrap();
        let observation = board.observe_text().unwrap().unwrap();
        let token = core.begin_observation(observation).unwrap();
        core.commit_observation(token, 1001, &mut board).unwrap()
    };
    assert!(matches!(
        copy("private fixture"),
        ObservationResult::Suppressed(ObservationSuppression::LocalOnly)
    ));
    assert!(matches!(
        copy("ordinary fixture"),
        ObservationResult::Queued(_)
    ));
    drop(core);

    let snapshot = AgentCore::open(&state).unwrap().snapshot().unwrap();
    assert_eq!(snapshot.outbox.len(), 1);
    assert!(snapshot.outbox[0].event.content.as_storage_blob() == b"ordinary fixture");
}
