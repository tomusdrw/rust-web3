use std::sync::Mutex;

struct TransportLogs(Mutex<Vec<String>>);

static LOGS: TransportLogs = TransportLogs(Mutex::new(Vec::new()));

impl log::Log for TransportLogs {
    fn enabled(&self, metadata: &log::Metadata<'_>) -> bool {
        metadata.target().starts_with("web3::transports::")
    }

    fn log(&self, record: &log::Record<'_>) {
        if self.enabled(record.metadata()) {
            self.0.lock().unwrap().push(record.args().to_string());
        }
    }

    fn flush(&self) {}
}

// Each transport integration test binary installs this logger once.
pub fn start() {
    log::set_logger(&LOGS).unwrap();
    log::set_max_level(log::LevelFilter::Trace);
}

pub fn assert_omitted(markers: &[&str]) {
    let records = std::mem::take(&mut *LOGS.0.lock().unwrap());
    assert!(!records.is_empty(), "expected transport diagnostics");
    for marker in markers {
        // Raw WebSocket frames can also appear as debug-formatted byte arrays.
        let bytes = format!("{:?}", marker.as_bytes());
        assert!(
            records
                .iter()
                .all(|line| !line.contains(marker) && !line.contains(&bytes[1..bytes.len() - 1])),
            "found {marker:?} in transport diagnostics"
        );
    }
}
