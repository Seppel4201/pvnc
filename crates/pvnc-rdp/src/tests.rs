use super::*;
use ironrdp_pdu::input::fast_path::{FastPathInputEvent, KeyboardFlags};

#[test]
fn targets() {
    assert_eq!(target("192.168.1.20"), ("192.168.1.20".into(), 3389));
    assert_eq!(target("pc:3390"), ("pc".into(), 3390));
    assert_eq!(target("fe80::1"), ("fe80::1".into(), 3389));
    assert_eq!(target("[fe80::1]:3390"), ("fe80::1".into(), 3390));
}

#[test]
fn users() {
    assert_eq!(split_user("anna"), ("anna".into(), None));
    assert_eq!(
        split_user("OFFICE\\anna"),
        ("anna".into(), Some("OFFICE".into()))
    );
    assert_eq!(
        split_user("anna@outlook.com"),
        ("anna@outlook.com".into(), None)
    );
}

#[test]
fn text_lifts_held_modifiers() {
    let mut db = Database::new();
    // AltGr held (Windows reports it as Ctrl + Alt).
    let down: Vec<_> = to_operations(&mut db, Event::Key((false, 0x1d), true))
        .into_iter()
        .chain(to_operations(&mut db, Event::Key((true, 0x38), true)))
        .collect();
    assert_eq!(down.len(), 2);
    let ev: Vec<_> = to_operations(&mut db, Event::Text("@".into()))
        .into_iter()
        .collect();
    let kinds: Vec<String> = ev
        .iter()
        .map(|e| match e {
            FastPathInputEvent::KeyboardEvent(f, code) => {
                format!(
                    "key {code:#x} {}",
                    if f.contains(KeyboardFlags::RELEASE) {
                        "up"
                    } else {
                        "down"
                    }
                )
            }
            FastPathInputEvent::UnicodeKeyboardEvent(f, c) => {
                format!(
                    "char {c:#x} {}",
                    if f.contains(KeyboardFlags::RELEASE) {
                        "up"
                    } else {
                        "down"
                    }
                )
            }
            other => format!("{other:?}"),
        })
        .collect();
    assert_eq!(
        kinds,
        [
            "key 0x1d up",
            "key 0x38 up",
            "char 0x40 down",
            "char 0x40 up",
            "key 0x1d down",
            "key 0x38 down"
        ]
    );
}

#[test]
fn connection_refused_is_an_io_error() {
    // Nothing listens on this port.
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap();
    drop(l);
    let r = connect(Options {
        addr: &addr.to_string(),
        user: "a",
        password: "b",
        size: (800, 600),
        // Windows retries a refused connection for about two seconds before giving up.
        timeout: Duration::from_secs(10),
        pin: Pin::FirstUse,
    });
    assert!(matches!(r, Err(Error::Io(e)) if e.kind() == ErrorKind::ConnectionRefused));
}
