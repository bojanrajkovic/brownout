//! Runs the CLI commands against a server over mTLS.

#[path = "common/host.rs"]
mod host;
#[path = "common/mtls_server.rs"]
mod mtls_server;
#[path = "common/tls.rs"]
mod tls;

use std::fs;
use std::process::Output;

use mtls_server::Server;
use tokio::process::Command;

/// Runs `brownout` with `args`, plus the flags that connect it to `server` as `dns_name`.
async fn brownout(server: &Server, dns_name: &str, args: &[&str]) -> Output {
    let tls = server.ca.client(dns_name);
    let directory = server.directory.path();
    let cert = directory.join(format!("{dns_name}.crt"));
    let key = directory.join(format!("{dns_name}.key"));
    fs::write(&cert, tls.cert).unwrap();
    fs::write(&key, tls.key).unwrap();

    Command::new(env!("CARGO_BIN_EXE_brownout"))
        .args(args)
        .args(["--server", server.url.as_str()])
        .arg("--cert")
        .arg(cert)
        .arg("--key")
        .arg(key)
        .arg("--ca")
        .arg(directory.join("ca.crt"))
        .output()
        .await
        .unwrap()
}

fn stdout(output: &Output) -> &str {
    str::from_utf8(&output.stdout).unwrap()
}

fn stderr(output: &Output) -> &str {
    str::from_utf8(&output.stderr).unwrap()
}

#[tokio::test]
async fn status_prints_the_state_of_the_ups_and_the_policy() {
    let server = Server::start("on-mains", "1h");
    server.wait_until_listening().await;

    let output = brownout(&server, "reader.test", &["status"]).await;

    assert!(output.status.success(), "{}", stderr(&output));
    let report = stdout(&output);
    assert!(report.contains("Policy:          online\n"), "{report}");
    assert!(report.contains("Power source:    mains\n"), "{report}");
}

#[tokio::test]
async fn beeper_off_turns_the_beeper_off() {
    let server = Server::start("on-mains", "1h");
    server.wait_until_listening().await;

    let output = brownout(&server, "admin.test", &["beeper", "off"]).await;

    assert!(output.status.success(), "{}", stderr(&output));
    // The server publishes the new reading at its next poll, so the status may need a retry.
    for _ in 0..100 {
        let status = brownout(&server, "admin.test", &["status"]).await;
        if stdout(&status).contains("Beeper:          off\n") {
            return;
        }
    }
    panic!("the beeper stayed on");
}

#[tokio::test]
async fn a_command_fails_when_the_certificate_lacks_the_command_permission() {
    let server = Server::start("on-mains", "1h");
    server.wait_until_listening().await;

    let output = brownout(&server, "reader.test", &["test-battery", "quick"]).await;

    assert!(!output.status.success());
    assert!(
        stderr(&output).contains("the caller needs the `command` permission"),
        "{}",
        stderr(&output)
    );
}
