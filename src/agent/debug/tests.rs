use super::{
    Debugging, Decision, OFF, Ptrace, Readiness, Registry, TargetPid, readiness,
    wire::{Directive, Down, Role, Up, decode_down, encode_up},
};
use crate::agent::{client::Client, host::Root, scratch::Scratch, wire::Server};
use std::sync::{Arc, atomic::AtomicBool};

fn root(files: &[(&str, &str)]) -> Scratch {
    let scratch = Scratch::new();
    for (path, text) in files {
        let path = scratch.path().join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }
    scratch
}

const NO_CAPS: (&str, &str) = ("proc/self/status", "CapEff:\t0000000000000000\n");
const PTRACE_CAP: (&str, &str) = ("proc/self/status", "CapEff:\t0000000000080000\n");

#[test]
fn readiness_is_off_unless_allowed_and_needs_ptrace_rights() {
    let caps = root(&[PTRACE_CAP, ("proc/sys/kernel/yama/ptrace_scope", "3\n")]);
    assert_eq!(readiness(false, &Root::at(caps.path())), Readiness::Off);
    assert_eq!(
        readiness(true, &Root::at(caps.path())),
        Readiness::Ready(Ptrace::Capability)
    );

    let yama = root(&[NO_CAPS, ("proc/sys/kernel/yama/ptrace_scope", "1\n")]);
    assert!(matches!(
        readiness(true, &Root::at(yama.path())),
        Readiness::Blocked(_)
    ));
    let classic = root(&[NO_CAPS, ("proc/sys/kernel/yama/ptrace_scope", "0\n")]);
    assert_eq!(
        readiness(true, &Root::at(classic.path())),
        Readiness::Ready(Ptrace::SameUser)
    );

    let reported = serde_json::to_value(super::Inventory::from(readiness(
        false,
        &Root::at(caps.path()),
    )))
    .unwrap();
    assert_eq!(reported["ready"], false);
    assert_eq!(reported["reason"], OFF);
}

#[test]
fn only_user_processes_nobody_traces_are_targets() {
    let scratch = root(&[
        ("proc/42/status", "Name:\tapp\nTracerPid:\t0\n"),
        ("proc/42/maps", "00400000-00401000 r-xp 0 0:0 0 /app\n"),
        ("proc/43/status", "Name:\tkworker\nTracerPid:\t0\n"),
        ("proc/44/status", "Name:\tapp\nTracerPid:\t17\n"),
        ("proc/44/maps", "00400000-00401000 r-xp 0 0:0 0 /app\n"),
    ]);
    let at = Root::at(scratch.path());
    assert_eq!(TargetPid::check(42, &at).map(TargetPid::get), Ok(42));
    for pid in [0, 1, std::process::id(), 43, 44, 99] {
        assert!(TargetPid::check(pid, &at).is_err(), "{pid}");
    }
}

fn debugging(
    allow: bool,
    scratch: &Scratch,
    launched: Arc<std::sync::Mutex<Vec<u32>>>,
) -> Debugging {
    let server = Server::parse("http://127.0.0.1:9").unwrap().0;
    let held = Arc::new(std::sync::Mutex::new(Vec::new()));
    Debugging {
        allow: Arc::new(AtomicBool::new(allow)),
        launcher: Some(Arc::new(move |session| {
            launched.lock().unwrap().push(session.pid.get());
            held.lock().unwrap().push(session);
        })),
        registry: Registry::default(),
        client: Arc::new(Client::new(server, None).unwrap()),
        token: Arc::new(|| None),
        root: Root::at(scratch.path()),
    }
}

#[test]
fn an_agent_without_the_opt_in_refuses_and_never_attaches() {
    let scratch = root(&[
        PTRACE_CAP,
        ("proc/42/status", "TracerPid:\t0\n"),
        ("proc/42/maps", "x\n"),
    ]);
    let launched = Arc::default();
    let off = debugging(false, &scratch, Arc::clone(&launched));
    let directive = Directive {
        session: 7,
        pid: 42,
    };
    assert_eq!(off.decide(directive), Decision::Refuse(OFF));
    off.handle(&[Directive {
        session: 8,
        pid: 42,
    }]);
    assert!(launched.lock().unwrap().is_empty());
    assert_eq!(off.registry.live(), 0);

    let on = debugging(true, &scratch, Arc::clone(&launched));
    on.handle(&[directive, directive]);
    assert_eq!(*launched.lock().unwrap(), [42]);
    assert_eq!(on.registry.live(), 1);
    assert_eq!(
        on.decide(Directive {
            session: 9,
            pid: 42
        }),
        Decision::Refuse("this machine is already in a debug session")
    );
}

#[test]
fn records_match_the_bytes_services_sends() {
    // services' encode_down of Join { page: 7, role: View }, Text, Leave, End.
    let mut bytes = vec![1, 7, 0, 0, 0, 1, 0, 0, 0, 1];
    bytes.extend([2, 7, 0, 0, 0, 2, 0, 0, 0, b'{', b'}']);
    bytes.extend([3, 7, 0, 0, 0, 0, 0, 0, 0]);
    bytes.extend([4, 0, 0, 0, 0, 4, 0, 0, 0, b'i', b'd', b'l', b'e']);
    assert_eq!(
        decode_down(&bytes),
        Ok(vec![
            Down::Join {
                page: 7,
                role: Role::View
            },
            Down::Text {
                page: 7,
                text: b"{}".to_vec()
            },
            Down::Leave { page: 7 },
            Down::End {
                reason: "idle".to_owned()
            },
        ])
    );
    assert_eq!(encode_up(&[Up::Attached]), [16, 0, 0, 0, 0, 0, 0, 0, 0]);
    assert!(decode_down(&[1, 0, 0, 0, 0, 255, 255, 255, 255]).is_err());
}

proptest::proptest! {
    #[test]
    fn decoding_any_bytes_never_panics(bytes in proptest::collection::vec(proptest::prelude::any::<u8>(), 0..64)) {
        let _ = decode_down(&bytes);
    }
}
