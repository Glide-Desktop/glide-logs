use std::hash::{Hash, Hasher};
use std::io::{BufReader, ErrorKind, Write};
use std::os::unix::net::UnixStream;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use glide_log_ipc::{LogEntry, LogQuery, LogRequest, LogResponse, read_line_capped, socket_path};
use iced::futures::channel::mpsc::Sender;
use iced::futures::{SinkExt, Stream};

const STREAM_POLL_TIMEOUT: Duration = Duration::from_secs(1);
/// Every batch rebuilds the list on screen, so entries are gathered for this long first.
const BATCH_TIME: Duration = Duration::from_millis(100);
const RECONNECT_DELAY: Duration = Duration::from_secs(3);

#[derive(Debug, Clone)]
pub enum StreamEvent {
    Connected,
    Disconnected,
    Entries(Vec<LogEntry>),
}

#[derive(Debug, Clone, Default)]
pub struct TailFilter(Arc<Mutex<Option<LogQuery>>>);

impl TailFilter {
    pub fn set(&self, query: Option<LogQuery>) {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = query;
    }

    fn shows(&self, entry: &LogEntry) -> bool {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).as_ref().is_some_and(|query| query.matches(entry))
    }
}

impl Hash for TailFilter {
    fn hash<H: Hasher>(&self, _state: &mut H) {}
}

pub fn stream_logs(filter: &TailFilter) -> impl Stream<Item = StreamEvent> + use<> {
    let filter = filter.clone();
    iced::stream::channel(128, async move |mut output| {
        let mut sender = output.clone();
        let _ = std::thread::Builder::new().name("glide-logs-tail".into()).spawn(move || {
            let mut first_attempt = true;
            loop {
                let was_connected = pump_tail(&mut sender, &filter);
                if sender.is_closed() {
                    return;
                }
                if was_connected || first_attempt {
                    let _ = sender.try_send(StreamEvent::Disconnected);
                }
                first_attempt = false;
                std::thread::sleep(RECONNECT_DELAY);
            }
        });
        let _ = output.flush().await;
        std::future::pending::<()>().await;
    })
}

fn pump_tail(sender: &mut Sender<StreamEvent>, filter: &TailFilter) -> bool {
    let Some(path) = socket_path().filter(|p| p.exists()) else {
        return false;
    };
    let Ok(mut stream) = UnixStream::connect(&path) else {
        return false;
    };
    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
    let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));

    let request = LogRequest::TailLogs { query: LogQuery::default() };
    let Ok(mut payload) = serde_json::to_string(&request) else {
        return false;
    };
    payload.push('\n');
    if stream.write_all(payload.as_bytes()).is_err() || stream.flush().is_err() {
        return false;
    }

    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    match read_line_capped(&mut reader, &mut line) {
        Ok(n) if n > 0 => {
            if !matches!(serde_json::from_str::<LogResponse>(line.trim()), Ok(LogResponse::Subscribed)) {
                return false;
            }
        }
        _ => return false,
    }

    if sender.try_send(StreamEvent::Connected).is_err() && sender.is_closed() {
        return true;
    }
    pump_entries(sender, reader, filter);
    true
}

fn pump_entries(sender: &mut Sender<StreamEvent>, mut reader: BufReader<UnixStream>, filter: &TailFilter) {
    let mut line = String::new();
    let mut batch = Vec::new();
    let mut flushed = Instant::now();
    loop {
        if !batch.is_empty() && flushed.elapsed() >= BATCH_TIME {
            flushed = Instant::now();
            match sender.try_send(StreamEvent::Entries(std::mem::take(&mut batch))) {
                // The window is behind: keep the entries for the next batch.
                Err(err) if err.is_full() => {
                    if let StreamEvent::Entries(entries) = err.into_inner() {
                        batch = entries;
                    }
                }
                Err(_) => return,
                Ok(()) => {}
            }
        }
        let wait = if batch.is_empty() { STREAM_POLL_TIMEOUT } else { BATCH_TIME };
        if reader.get_ref().set_read_timeout(Some(wait)).is_err() {
            return;
        }
        match read_line_capped(&mut reader, &mut line) {
            Ok(0) => {
                if !batch.is_empty() {
                    let _ = sender.try_send(StreamEvent::Entries(batch));
                }
                return;
            }
            Ok(_) => {}
            // What was read of an unfinished line stays in `line`.
            Err(err) if matches!(err.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                if sender.is_closed() {
                    return;
                }
                continue;
            }
            Err(_) => return,
        }
        if let Ok(LogResponse::Entry { entry }) = serde_json::from_str::<LogResponse>(line.trim())
            && filter.shows(&entry)
        {
            batch.push(entry);
        }
        line.clear();
    }
}

#[cfg(test)]
mod tests {
    use glide_log_ipc::LogLevel;

    use super::*;

    #[test]
    fn a_burst_arrives_as_batches_and_an_unfinished_line_is_not_lost() {
        let at_level = |level: &str, message: &str| {
            let raw =
                format!(r#"{{"ts_ms":0,"ts_iso":"","source":"","level":"{level}","target":"","message":"{message}"}}"#);
            let entry: LogEntry = serde_json::from_str(&raw).unwrap();
            serde_json::to_string(&LogResponse::Entry { entry }).unwrap() + "\n"
        };
        let line = |message: &str| at_level("INFO", message);
        let (mut daemon, window) = UnixStream::pair().unwrap();
        let (mut sender, mut events) = iced::futures::channel::mpsc::channel(8);
        let filter = TailFilter::default();
        filter.set(Some(LogQuery { levels: vec![LogLevel::Info], ..LogQuery::default() }));
        let pump = std::thread::spawn(move || pump_entries(&mut sender, BufReader::new(window), &filter));
        let last = line("last");
        let (head, tail) = last.split_at(10);
        daemon.write_all((line("one") + &at_level("TRACE", "hidden") + &line("two") + head).as_bytes()).unwrap();
        std::thread::sleep(BATCH_TIME * 3);
        daemon.write_all(tail.as_bytes()).unwrap();
        drop(daemon);
        pump.join().unwrap();
        let mut batches = Vec::new();
        while let Ok(StreamEvent::Entries(entries)) = events.try_recv() {
            batches.push(entries.into_iter().map(|entry| entry.message).collect::<Vec<_>>());
        }
        assert_eq!(batches, [vec!["one", "two"], vec!["last"]]);
    }
}
