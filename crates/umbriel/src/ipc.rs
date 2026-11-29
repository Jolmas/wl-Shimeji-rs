//! Cliente no bloqueante del socket UNIX JSON de Umbriel.
//!
//! Port del cliente de `wl_shimeji.umbriel`: reconexión con retroceso
//! exponencial, suscripción a `windows`/`outputs` y lectura por líneas.

use serde_json::{Map, Value};
use std::{
    io::{self, Read, Write},
    os::unix::net::UnixStream,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

const SUBSCRIBE_REQUEST: &[u8] = b"{\"cmd\":\"subscribe\",\"events\":[\"windows\",\"outputs\"]}\n";
const LINE_MAX: usize = 65_536;
const CONNECT_TIMEOUT: Duration = Duration::from_millis(200);

#[derive(Debug, Default)]
pub struct Tick {
    pub events: Vec<(String, Value)>,
    /// El socket se conectó, se perdió o se reinició: hay que limpiar el estado.
    pub reset: bool,
}

enum ConnectOutcome {
    Connected,
    Failed { reset: bool },
}

pub struct Ipc {
    stream: Option<UnixStream>,
    socket_path: PathBuf,
    buffer: Vec<u8>,
    retry_at: Instant,
    failures: u32,
    announced: bool,
}

impl Ipc {
    pub fn new(socket_path: PathBuf) -> Self {
        Self {
            stream: None,
            socket_path,
            buffer: Vec::new(),
            retry_at: Instant::now(),
            failures: 0,
            announced: false,
        }
    }

    pub fn connected(&self) -> bool {
        self.stream.is_some()
    }

    /// true cuando el socket existe; se usa para decidir si el backend es
    /// aplicable al entorno actual.
    #[allow(dead_code)] // Se usará al sondear la disponibilidad del compositor.
    pub fn socket_exists(&self) -> bool {
        Path::new(&self.socket_path).exists()
    }

    fn backoff(failures: u32) -> Duration {
        let shift = failures.min(5);
        Duration::from_secs((1u64 << shift).min(30))
    }

    fn schedule_retry(&mut self) {
        self.retry_at = Instant::now() + Self::backoff(self.failures);
        self.failures += 1;
    }

    fn disconnect(&mut self, reason: &str) -> bool {
        let had_connection = self.stream.take().is_some();
        self.buffer.clear();
        self.schedule_retry();
        if had_connection {
            log::warn!("Umbriel IPC desconectado ({reason}); reintentando");
        }
        had_connection
    }

    fn connect(&mut self) -> ConnectOutcome {
        let stream = match UnixStream::connect(&self.socket_path) {
            Ok(stream) => stream,
            Err(err) => {
                if !self.announced {
                    log::debug!(
                        "Umbriel IPC no disponible en {}: {err}",
                        self.socket_path.display()
                    );
                    self.announced = true;
                }
                self.schedule_retry();
                return ConnectOutcome::Failed { reset: false };
            }
        };
        if let Err(err) = stream.set_nonblocking(true) {
            log::warn!("No se pudo poner el socket de Umbriel en no bloqueante: {err}");
            self.schedule_retry();
            return ConnectOutcome::Failed { reset: false };
        }

        self.stream = Some(stream);
        self.buffer.clear();
        if let Err(err) = self.write_all(SUBSCRIBE_REQUEST) {
            let _ = self.disconnect("subscribe failed");
            log::warn!("No se pudo suscribir al socket de Umbriel: {err}");
            return ConnectOutcome::Failed { reset: true };
        }

        self.failures = 0;
        self.announced = false;
        log::info!(
            "Conectado al IPC de Umbriel en {}",
            self.socket_path.display()
        );
        ConnectOutcome::Connected
    }

    /// Conexión y drenaje sin bloquear más que `CONNECT_TIMEOUT` al escribir.
    pub fn tick(&mut self) -> Tick {
        let mut result = Tick::default();

        if self.stream.is_none() {
            if Instant::now() < self.retry_at {
                return result;
            }
            match self.connect() {
                ConnectOutcome::Connected => result.reset = true,
                ConnectOutcome::Failed { reset } => {
                    result.reset = reset;
                    return result;
                }
            }
        }

        let mut chunk = [0u8; 16_384];
        let mut lost: Option<String> = None;
        loop {
            match self.stream.as_ref().unwrap().read(&mut chunk) {
                Ok(0) => {
                    lost = Some("socket closed".to_string());
                    break;
                }
                Ok(n) => {
                    self.buffer.extend_from_slice(&chunk[..n]);
                    if self.buffer.len() > LINE_MAX {
                        log::warn!("Línea IPC de Umbriel demasiado larga; descartando");
                        self.buffer.clear();
                        break;
                    }
                }
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => break,
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(err) => {
                    lost = Some(format!("read failed: {err}"));
                    break;
                }
            }
        }
        if let Some(reason) = lost {
            if self.disconnect(&reason) {
                result.reset = true;
            }
            return result;
        }

        while let Some(pos) = self.buffer.iter().position(|byte| *byte == b'\n') {
            let line: Vec<u8> = self.buffer.drain(..=pos).collect();
            result.events.extend(parse_line(&line[..line.len() - 1]));
        }
        result
    }

    fn write_all(&mut self, bytes: &[u8]) -> io::Result<()> {
        let deadline = Instant::now() + CONNECT_TIMEOUT;
        let mut offset = 0;
        while offset < bytes.len() {
            let stream = self
                .stream
                .as_mut()
                .ok_or_else(|| io::Error::new(io::ErrorKind::BrokenPipe, "not connected"))?;
            match stream.write(&bytes[offset..]) {
                Ok(0) => {
                    return Err(io::Error::new(
                        io::ErrorKind::WriteZero,
                        "short write to Umbriel socket",
                    ));
                }
                Ok(n) => offset += n,
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                    if Instant::now() >= deadline {
                        return Err(err);
                    }
                    std::thread::sleep(Duration::from_millis(1));
                }
                Err(err) => return Err(err),
            }
        }
        Ok(())
    }

    /// Envía una acción; el wrapper `cmd = action` se añade aquí.
    pub fn send_action(&mut self, request: &mut Map<String, Value>) -> bool {
        if !self.connected() {
            return false;
        }
        request.insert("cmd".to_string(), Value::String("action".to_string()));
        let Ok(mut line) = serde_json::to_vec(request) else {
            return false;
        };
        line.push(b'\n');
        self.write_all(&line).is_ok()
    }
}

fn parse_line(line: &[u8]) -> Vec<(String, Value)> {
    let message: Value = match serde_json::from_slice(line) {
        Ok(value) => value,
        Err(err) => {
            log::debug!("JSON inválido desde Umbriel: {err}");
            return Vec::new();
        }
    };
    let Some(object) = message.as_object() else {
        return Vec::new();
    };
    if let Some(event) = object.get("event").and_then(Value::as_str) {
        let data = object.get("data").cloned().unwrap_or(Value::Null);
        vec![(event.to_string(), data)]
    } else if let Some(err) = object.get("err").and_then(Value::as_str) {
        log::warn!("Umbriel respondió: {err}");
        Vec::new()
    } else {
        Vec::new()
    }
}

#[cfg(test)]
mod tests {
    use super::parse_line;
    use serde_json::json;

    #[test]
    fn parses_events_and_errors() {
        let line = br#"{"event":"windows","data":[]}"#;
        let parsed = parse_line(line);
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].0, "windows");
        assert!(parse_line(br#"{"err":"bad cmd"}"#).is_empty());
        assert!(parse_line(b"not json").is_empty());
    }

    #[test]
    fn json_macro_is_usable() {
        assert_eq!(json!({"a": 1})["a"], 1);
    }
}
