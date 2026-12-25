//! A reload can add the first backend source of a running proxy.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

struct Proxy(Child);

impl Drop for Proxy {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn a_reload_starts_the_first_backend_source() {
    let consul = TcpListener::bind("127.0.0.1:0").unwrap();
    let consul_addr = consul.local_addr().unwrap();
    let (asked, was_asked) = mpsc::channel();
    std::thread::spawn(move || {
        for stream in consul.incoming() {
            let Ok(mut stream) = stream else { return };
            let _ = stream.read(&mut [0u8; 4096]);
            let _ = stream.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\n[]");
            let _ = asked.send(());
        }
    });

    // A fixed port, so the test can tell that the proxy runs on the first config.
    let listener = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap();
    let config = |sources: &str, pool: &str| {
        format!(
            "settings:\n  admin: {{ listen: \"127.0.0.1:0\" }}\n{sources}pools:\n  - {{ name: p, {pool} }}\n\
             listeners:\n  - {{ name: l, bind: \"{listener}\", pool: p }}\n"
        )
    };
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("wayhouse.yaml");
    std::fs::write(&path, config("", "targets: [\"127.0.0.1:1\"]")).unwrap();
    let _proxy = Proxy(
        Command::new(env!("CARGO_BIN_EXE_wayhouse"))
            .arg("--config")
            .arg(&path)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );

    let up = (0..100).any(|_| {
        std::thread::sleep(Duration::from_millis(100));
        TcpStream::connect(listener).is_ok()
    });
    assert!(up, "the proxy did not start");

    let with_source = config(
        &format!(
            "backend_sources:\n  - {{ name: s, type: consul, service: game, consul_addr: \"http://{consul_addr}\", refresh_interval_sec: 1 }}\n"
        ),
        "source: s",
    );
    // Written again until it is seen: the first write can land before the file is watched.
    for _ in 0..20 {
        std::fs::write(&path, &with_source).unwrap();
        if was_asked.recv_timeout(Duration::from_secs(1)).is_ok() {
            return;
        }
    }
    panic!("the source added by the reload never asked Consul");
}
