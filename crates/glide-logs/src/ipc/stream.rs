use std::io::{BufReader, Write};
use std::os::unix::net::UnixStream;
use std::time::Duration;

use glide_log_ipc::{LogEntry, LogQuery, LogRequest, LogResponse, read_line_capped, socket_path};
use iced::futures::{SinkExt, Stream};

const STREAM_POLL_TIMEOUT: Duration = Duration::from_secs(1);
const RECONNECT_DELAY: Duration = Duration::from_secs(3);

#[derive(Debug, Clone)]
pub enum StreamEvent {
    Connected,
    Disconnected,
    Entry(LogEntry),
}

pub fn stream_logs() -> impl Stream<Item = StreamEvent> {
    iced::stream::channel(128, async |mut output| {
        let mut sender = output.clone();
        let _ = std::thread::Builder::new().name("glide-logs-tail".into()).spawn(move || {
            loop {
                let was_connected = pump_tail(&mut sender);
                if sender.is_closed() {
                    return;
                }
                if was_connected {
                    let _ = sender.try_send(StreamEvent::Disconnected);
                }
                std::thread::sleep(RECONNECT_DELAY);
            }
        });
        let _ = output.flush().await;
        std::future::pending::<()>().await;
    })
}

fn pump_tail(sender: &mut iced::futures::channel::mpsc::Sender<StreamEvent>) -> bool {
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
    if reader.get_ref().set_read_timeout(Some(STREAM_POLL_TIMEOUT)).is_err() {
        return true;
    }

    loop {
        line.clear();
        match read_line_capped(&mut reader, &mut line) {
            Ok(0) => return true,
            Ok(_) => {}
            Err(err) if matches!(err.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => {
                if sender.is_closed() {
                    return true;
                }
                continue;
            }
            Err(_) => return true,
        }
        if let Ok(LogResponse::Entry { entry }) = serde_json::from_str::<LogResponse>(line.trim())
            && sender.try_send(StreamEvent::Entry(entry)).is_err()
            && sender.is_closed()
        {
            return true;
        }
    }
}
