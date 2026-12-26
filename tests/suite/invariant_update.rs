use crate::support;

use std::{thread, time::Duration};
use support::{OVERGIT, OutputExt as _, Sandbox, checked};
use tiny_http::{Header, Response, Server};

#[test]
fn malformed_loopback_port_is_rejected_before_fetching() {
    let repo = Sandbox::new(&[]);
    let out = checked(
        repo.command(OVERGIT)
            .env("PATH", repo.temporary.path())
            .env("OVERGIT_UPDATE_BASE_URL", "http://localhost:port")
            .args(["update", "--check"]),
        1,
    );
    assert!(
        out.stderr_text().contains("must use https://"),
        "{}",
        out.stderr_text()
    );
}

#[test]
fn checking_an_update_follows_a_relative_loopback_redirect() {
    let server = Server::http("127.0.0.1:0").unwrap();
    let url = format!("http://{}", server.server_addr());
    let worker = thread::spawn(move || {
        let next = || {
            server
                .recv_timeout(Duration::from_secs(8))
                .unwrap()
                .unwrap()
        };
        let first = next();
        assert_eq!(first.url(), "/channel-main/channel.kv");
        first
            .respond(
                Response::empty(302)
                    .with_header(Header::from_bytes("Location", "/latest").unwrap()),
            )
            .unwrap();
        let redirected = next();
        assert_eq!(redirected.url(), "/latest");
        redirected
            .respond(Response::from_string(
                "version=0.1.0-main.99.g1234567\ntag=main-99-g1234567\n",
            ))
            .unwrap();
    });
    let repo = Sandbox::new(&[]);
    checked(
        repo.command(OVERGIT)
            .env("OVERGIT_UPDATE_BASE_URL", url)
            .args(["update", "--check"]),
        0,
    );
    worker.join().unwrap();
}
