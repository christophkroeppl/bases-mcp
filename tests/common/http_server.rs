//! The server binary in HTTP mode, as a process of its own.

use std::io::{BufRead, BufReader};
use std::net::SocketAddr;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::thread::JoinHandle;
use std::time::Duration;

/// A limit for a server that never comes up, not how long one takes.
const STARTUP_TIMEOUT: Duration = Duration::from_secs(60);

/// A spawned server that is listening, killed on drop.
pub struct HttpServerProcess {
    pub child: Child,
    /// The address the server says it bound.
    pub address: SocketAddr,
    stderr: Option<JoinHandle<String>>,
}

impl HttpServerProcess {
    /// Spawn `command` on a port of the kernel's choice and wait until it listens.
    ///
    /// The server names its address on stderr. A port picked here and released for the
    /// server to bind can go to another test's server in between, and then a client
    /// talks to that one until it is shut down.
    pub fn start(command: &mut Command) -> Self {
        let mut child = command
            .args(["--transport", "http"])
            .env("MCP_HTTP_PORT", "0")
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .expect("the binary spawns");
        let lines = BufReader::new(child.stderr.take().expect("stderr is piped")).lines();
        let (announce, announced) = mpsc::channel();
        let stderr = std::thread::spawn(move || {
            let mut text = String::new();
            for line in lines.map_while(Result::ok) {
                if let Some(address) = announced_address(&line) {
                    let _ = announce.send(address);
                }
                text.push_str(&line);
                text.push('\n');
            }
            text
        });
        let mut server = Self {
            child,
            address: SocketAddr::from(([0, 0, 0, 0], 0)),
            stderr: Some(stderr),
        };
        match announced.recv_timeout(STARTUP_TIMEOUT) {
            Ok(address) => server.address = address,
            Err(error) => {
                let _ = server.child.kill();
                panic!(
                    "the HTTP server did not start listening ({error}): {}",
                    server.stderr()
                );
            }
        }
        server
    }

    /// Everything the server wrote to stderr. Waits for it to exit.
    pub fn stderr(&mut self) -> String {
        self.stderr
            .take()
            .expect("stderr is read once")
            .join()
            .expect("the reader does not panic")
    }
}

impl Drop for HttpServerProcess {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn announced_address(line: &str) -> Option<SocketAddr> {
    let (_, url) = line.split_once("listening on http://")?;
    url.split('/').next()?.parse().ok()
}
