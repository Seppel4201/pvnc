//! A small stand-in for macOS Screen Sharing, to test login and screen updates.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::thread::JoinHandle;

use flate2::{Compress, Compression, FlushCompress};

use super::*;

const USER: &str = "seppel";
const PASS: &str = "Sommer2026!";

/// What the fake server saw from the client.
#[derive(Debug, Default)]
struct Seen {
    credentials: Option<(String, String)>,
    pixel_format: Vec<u8>,
    encodings: Vec<i32>,
    input: Vec<u8>,
}

fn serve(
    security: Vec<u8>,
    script: impl FnOnce(&mut TcpStream) + Send + 'static,
) -> (String, JoinHandle<Seen>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let h = std::thread::spawn(move || {
        let (mut s, _) = listener.accept().unwrap();
        // A test that goes wrong must fail, not hang.
        s.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
        let mut seen = Seen::default();
        s.write_all(b"RFB 003.889\n").unwrap();
        let mut v = [0u8; 12];
        s.read_exact(&mut v).unwrap();
        assert_eq!(&v, b"RFB 003.008\n");
        s.write_all(&[security.len() as u8]).unwrap();
        s.write_all(&security).unwrap();
        let chosen = read_u8(&mut s).unwrap();
        if chosen == SEC_VNC {
            let challenge: [u8; 16] = core::array::from_fn(|i| i as u8 * 3 + 1);
            s.write_all(&challenge).unwrap();
            let mut answer = [0u8; 16];
            s.read_exact(&mut answer).unwrap();
            let ok = answer == auth::vnc_response(&challenge, "vncpass");
            seen.credentials = Some((
                String::new(),
                if ok { "vncpass".into() } else { "?".into() },
            ));
            if !ok {
                s.write_all(&1u32.to_be_bytes()).unwrap();
                s.write_all(&0u32.to_be_bytes()).unwrap();
                return seen;
            }
        }
        if chosen == SEC_APPLE {
            let server = auth::server::Server::new(&mut rand::thread_rng());
            let p = &server.params;
            s.write_all(&2u16.to_be_bytes()).unwrap();
            s.write_all(&(p.key_len as u16).to_be_bytes()).unwrap();
            s.write_all(&auth::fixed_be(&p.prime, p.key_len)).unwrap();
            s.write_all(&auth::fixed_be(&p.server_public, p.key_len))
                .unwrap();
            let mut answer = vec![0u8; 2 * auth::FIELD + p.key_len];
            s.read_exact(&mut answer).unwrap();
            let creds = server.open(&answer);
            let ok = creds == (USER.to_string(), PASS.to_string());
            seen.credentials = Some(creds);
            if !ok {
                s.write_all(&1u32.to_be_bytes()).unwrap();
                let reason = b"Authentication failed";
                s.write_all(&(reason.len() as u32).to_be_bytes()).unwrap();
                s.write_all(reason).unwrap();
                return seen;
            }
        }
        s.write_all(&0u32.to_be_bytes()).unwrap();
        assert_eq!(read_u8(&mut s).unwrap(), 1, "shared session");
        // ServerInit: 100 x 70, some 32-bit format, name.
        s.write_all(&100u16.to_be_bytes()).unwrap();
        s.write_all(&70u16.to_be_bytes()).unwrap();
        s.write_all(&[32, 24, 0, 1, 0, 255, 0, 255, 0, 255, 16, 8, 0, 0, 0, 0])
            .unwrap();
        let name = b"Mac mini";
        s.write_all(&(name.len() as u32).to_be_bytes()).unwrap();
        s.write_all(name).unwrap();

        let mut pf = vec![0u8; 20];
        s.read_exact(&mut pf).unwrap();
        seen.pixel_format = pf;
        let mut h = [0u8; 4];
        s.read_exact(&mut h).unwrap();
        assert_eq!(h[0], 2);
        for _ in 0..u16::from_be_bytes([h[2], h[3]]) {
            seen.encodings.push(read_u32(&mut s).unwrap() as i32);
        }
        let mut req = [0u8; 10];
        s.read_exact(&mut req).unwrap();
        assert_eq!(
            req,
            [3, 0, 0, 0, 0, 0, 0, 100, 0, 70],
            "first request is full"
        );
        script(&mut s);
        // Collect whatever input arrives until the client hangs up.
        let _ = s.read_to_end(&mut seen.input);
        seen
    });
    (addr, h)
}

fn rect_header(s: &mut TcpStream, x: u16, y: u16, w: u16, h: u16, enc: i32) {
    for v in [x, y, w, h] {
        s.write_all(&v.to_be_bytes()).unwrap();
    }
    s.write_all(&enc.to_be_bytes()).unwrap();
}

fn zrle(z: &mut Compress, raw: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(raw.len() + 64);
    z.compress_vec(raw, &mut out, FlushCompress::Sync).unwrap();
    out
}

const T: Duration = Duration::from_secs(5);

#[test]
fn logs_in_and_draws_updates() {
    let (addr, server) = serve(vec![35, SEC_APPLE, 2], |s| {
        let mut z = Compress::new(Compression::default(), true);
        // Update 1: whole screen green (ZRLE, solid tiles).
        s.write_all(&[0, 0, 0, 1]).unwrap();
        rect_header(s, 0, 0, 100, 70, ENC_ZRLE);
        let data = zrle(&mut z, &zrle::encode::solid_tiles(100, 70, [0, 200, 0]));
        s.write_all(&(data.len() as u32).to_be_bytes()).unwrap();
        s.write_all(&data).unwrap();
        // Update 2: a raw red 2x1 block at (10, 10), then copied to (50, 60), and a
        // second ZRLE rectangle on the same zlib stream.
        s.write_all(&[0, 0, 0, 3]).unwrap();
        rect_header(s, 10, 10, 2, 1, ENC_RAW);
        s.write_all(&[0, 0, 255, 0, 0, 0, 255, 0]).unwrap();
        rect_header(s, 50, 60, 2, 1, ENC_COPYRECT);
        s.write_all(&10u16.to_be_bytes()).unwrap();
        s.write_all(&10u16.to_be_bytes()).unwrap();
        rect_header(s, 90, 0, 10, 10, ENC_ZRLE);
        let data = zrle(&mut z, &zrle::encode::solid_tiles(10, 10, [255, 0, 0]));
        s.write_all(&(data.len() as u32).to_be_bytes()).unwrap();
        s.write_all(&data).unwrap();
    });

    let conn = connect(&addr, USER, PASS, T).unwrap();
    assert_eq!(
        (conn.name(), conn.width(), conn.height()),
        ("Mac mini", 100, 70)
    );
    let input = conn.input();
    let mut updates = Vec::new();
    conn.run(|u| {
        updates.push((
            u.damage,
            u.fb.pixel(1, 1),
            u.fb.pixel(50, 60),
            u.fb.pixel(95, 5),
        ));
        if updates.len() == 1 {
            input.pointer(1, 12, 34).unwrap();
            input.key(keysym::from_char('ü'), true).unwrap();
        }
        updates.len() < 2
    })
    .unwrap();

    assert_eq!(updates.len(), 2);
    let full = Rect {
        x: 0,
        y: 0,
        w: 100,
        h: 70,
    };
    assert_eq!(updates[0].0, full);
    assert_eq!(updates[0].1, [0, 200, 0, 255]);
    assert_eq!(
        updates[1].0,
        Rect {
            x: 10,
            y: 0,
            w: 90,
            h: 61
        }
    );
    assert_eq!(updates[1].2, [0, 0, 255, 255], "copied red block");
    assert_eq!(updates[1].3, [255, 0, 0, 255], "second ZRLE rect");

    let seen = server.join().unwrap();
    assert_eq!(seen.credentials, Some((USER.into(), PASS.into())));
    assert_eq!(
        &seen.pixel_format[4..],
        &[32, 24, 0, 1, 0, 255, 0, 255, 0, 255, 16, 8, 0, 0, 0, 0]
    );
    assert_eq!(seen.encodings[..2], [ENC_TIGHT, ENC_ZRLE]);
    // After each update an incremental request, then our pointer and key events.
    let req = [3u8, 1, 0, 0, 0, 0, 0, 100, 0, 70];
    assert_eq!(&seen.input[..10], &req);
    assert_eq!(&seen.input[10..16], &[5, 1, 0, 12, 0, 34]);
    assert_eq!(&seen.input[16..24], &[4, 1, 0, 0, 0, 0, 0, 0xfc]);
    assert_eq!(&seen.input[24..34], &req);
}

#[test]
fn wrong_password_is_rejected() {
    let (addr, server) = serve(vec![SEC_APPLE], |_| unreachable!());
    let err = connect(&addr, USER, "falsch", T).err().unwrap();
    assert!(
        matches!(&err, Error::Rejected(r) if r == "Authentication failed"),
        "{err}"
    );
    let seen = server.join().unwrap();
    assert_eq!(seen.credentials, Some((USER.into(), "falsch".into())));
}

#[test]
fn without_apple_login_nothing_is_sent() {
    // Only the classic VNC password (2) and Apple's undocumented types: we refuse
    // instead of falling back to something without the account password.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let h = std::thread::spawn(move || {
        let (mut s, _) = listener.accept().unwrap();
        s.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
        s.write_all(b"RFB 003.889\n").unwrap();
        let mut v = [0u8; 12];
        s.read_exact(&mut v).unwrap();
        s.write_all(&[3, 2, 33, 36]).unwrap();
        let mut rest = Vec::new();
        s.read_to_end(&mut rest).unwrap();
        rest
    });
    let err = connect(&addr, USER, PASS, T).err().unwrap();
    assert!(
        matches!(&err, Error::NoSupportedSecurity(o) if o == &[2, 33, 36]),
        "{err}"
    );
    assert!(h.join().unwrap().is_empty(), "no choice, no password sent");
}

#[test]
fn vnc_password_only_without_user_name() {
    // KDE / x11vnc: only the classic VNC password. Empty user name = opt in.
    let (addr, server) = serve(vec![SEC_VNC], |_| {});
    let conn = connect(&addr, "", "vncpass", T).unwrap();
    assert_eq!(conn.width(), 100);
    drop(conn);
    assert_eq!(
        server.join().unwrap().credentials,
        Some((String::new(), "vncpass".into()))
    );
}

#[test]
fn mac_login_is_preferred_over_vnc_password() {
    let (addr, server) = serve(vec![SEC_VNC, SEC_APPLE], |_| {});
    let conn = connect(&addr, USER, PASS, T).unwrap();
    drop(conn);
    assert_eq!(
        server.join().unwrap().credentials,
        Some((USER.into(), PASS.into()))
    );
}

#[test]
fn pointer_shape_is_handed_over() {
    let (addr, _server) = serve(vec![SEC_APPLE], |s| {
        s.write_all(&[0, 0, 0, 1]).unwrap();
        // 2x2 pointer, hot spot (1, 0): red, green / blue, white; right column hidden.
        rect_header(s, 1, 0, 2, 2, ENC_CURSOR);
        s.write_all(&[0, 0, 255, 0, 0, 255, 0, 0, 255, 0, 0, 0, 255, 255, 255, 0])
            .unwrap();
        s.write_all(&[0b1000_0000, 0b1000_0000]).unwrap();
    });
    let conn = connect(&addr, USER, PASS, T).unwrap();
    let mut got = None;
    conn.run(|u| {
        got = u.cursor.clone();
        assert!(u.damage.is_empty(), "a pointer shape changes no pixels");
        false
    })
    .unwrap();
    let c = got.expect("pointer shape");
    assert_eq!((c.width, c.height, c.hot_x, c.hot_y), (2, 2, 1, 0));
    assert_eq!(
        c.rgba,
        [
            255, 0, 0, 255, 0, 255, 0, 0, 0, 0, 255, 255, 255, 255, 255, 0
        ]
    );
}

#[test]
fn not_a_vnc_server() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    std::thread::spawn(move || {
        let (mut s, _) = listener.accept().unwrap();
        s.write_all(b"SSH-2.0-Open").unwrap();
    });
    assert!(matches!(
        connect(&addr, USER, PASS, T),
        Err(Error::NotRfb(_))
    ));
}

#[test]
fn rectangles_outside_the_screen_are_refused() {
    let (addr, _server) = serve(vec![SEC_APPLE], |s| {
        s.write_all(&[0, 0, 0, 1]).unwrap();
        rect_header(s, 95, 0, 10, 10, ENC_RAW);
    });
    let conn = connect(&addr, USER, PASS, T).unwrap();
    let err = conn.run(|_| true).unwrap_err();
    assert!(
        matches!(err, Error::Protocol(ProtocolError::OutOfBounds)),
        "{err}"
    );
}

#[test]
fn targets() {
    assert_eq!(target("192.168.50.82"), "192.168.50.82:5900");
    assert_eq!(target(" 192.168.50.82:5901 "), "192.168.50.82:5901");
    assert_eq!(target("mac-mini.local"), "mac-mini.local:5900");
    assert_eq!(target("fe80::1"), "[fe80::1]:5900");
    assert_eq!(target("[fe80::1]:5901"), "[fe80::1]:5901");
}

#[test]
fn versions() {
    assert_eq!(parse_version(b"RFB 003.889\n"), Some(889));
    assert_eq!(parse_version(b"RFB 003.008\n"), Some(8));
    assert_eq!(parse_version(b"HTTP/1.1 400"), None);
}
