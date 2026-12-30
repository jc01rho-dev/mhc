//! Tells a test in another process what the backend is doing.

use std::io::Write;
use std::net::{SocketAddr, TcpStream};

use crate::method::FakeMethod;

/// One line per call that begins, named as the method, and `Released` once
/// the backend is dropped.
pub(crate) struct Reports(TcpStream);

impl Reports {
    pub(crate) fn connect(listener: SocketAddr) -> Self {
        match TcpStream::connect(listener) {
            Ok(stream) => Self(stream),
            Err(error) => panic!("the scenario's reports_to {listener} is not reachable: {error}"),
        }
    }

    pub(crate) fn began(&mut self, method: FakeMethod) {
        self.line(&format!("{method:?}"));
    }

    fn line(&mut self, report: &str) {
        if let Err(error) = self.0.write_all(format!("{report}\n").as_bytes()) {
            eprintln!("fake backend: {report} is not reported: {error}");
        }
    }
}

impl Drop for Reports {
    fn drop(&mut self) {
        self.line("Released");
    }
}
