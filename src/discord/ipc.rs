//! Discord's local RPC transport: a named pipe carrying frames of a little-endian
//! opcode, a little-endian payload length, and a JSON payload.
use serde_json::{Value, json};
use std::{
    fs::{File, OpenOptions},
    io::{self, Read, Write},
    os::windows::io::AsRawHandle,
    thread,
    time::{Duration, Instant},
};
use windows::Win32::{Foundation::HANDLE, System::Pipes::PeekNamedPipe};

const HANDSHAKE: u32 = 0;
const FRAME: u32 = 1;
const CLOSE: u32 = 2;
const PING: u32 = 3;
const PONG: u32 = 4;
const MAX_FRAME: usize = 64 * 1024;
const REPLY_TIMEOUT: Duration = Duration::from_secs(5);
const POLL: Duration = Duration::from_millis(10);

pub(super) enum Failure {
    /// The pipe is gone or out of step; reconnect before the next update.
    Disconnected(io::Error),
    /// Discord answered but refused this activity. The connection is fine.
    Rejected(String),
}

impl From<io::Error> for Failure {
    fn from(error: io::Error) -> Self {
        Self::Disconnected(error)
    }
}

pub(super) struct Connection {
    pipe: File,
    nonce: u64,
}

impl Connection {
    /// Discord listens on the first free pipe from `prefix0` to `prefix9`.
    pub fn open(prefix: &str, client_id: &str) -> io::Result<Self> {
        let mut error = None;
        for index in 0..10 {
            let opened = OpenOptions::new()
                .read(true)
                .write(true)
                .open(format!("{prefix}{index}"));
            let result = opened.and_then(|pipe| {
                let mut connection = Self { pipe, nonce: 0 };
                connection.handshake(client_id).map(|()| connection)
            });
            match result {
                Ok(connection) => return Ok(connection),
                // Keep a handshake failure over a later "not found".
                Err(e) if error.is_none() || e.kind() != io::ErrorKind::NotFound => {
                    error = Some(e);
                }
                Err(_) => {}
            }
        }
        Err(error.unwrap_or_else(|| io::ErrorKind::NotFound.into()))
    }

    fn handshake(&mut self, client_id: &str) -> io::Result<()> {
        self.send(HANDSHAKE, &json!({ "v": 1, "client_id": client_id }))?;
        let deadline = Instant::now() + REPLY_TIMEOUT;
        loop {
            match self.receive(deadline)? {
                (FRAME, reply) if reply["evt"] == "READY" => return Ok(()),
                (CLOSE, reply) => return Err(closed(&reply)),
                (PING, reply) => self.send(PONG, &reply)?,
                _ => {}
            }
        }
    }

    /// Show `activity`, or clear the presence with `None`, and wait for Discord's reply.
    pub fn set_activity(&mut self, activity: Option<Value>) -> Result<(), Failure> {
        self.nonce += 1;
        let nonce = self.nonce.to_string();
        let mut args = json!({ "pid": std::process::id() });
        if let Some(activity) = activity {
            args["activity"] = activity;
        }
        self.send(
            FRAME,
            &json!({ "cmd": "SET_ACTIVITY", "args": args, "nonce": nonce }),
        )?;
        let deadline = Instant::now() + REPLY_TIMEOUT;
        loop {
            match self.receive(deadline)? {
                (FRAME, reply) if reply["nonce"] == nonce.as_str() => {
                    if reply["evt"] == "ERROR" {
                        let message = reply["data"]["message"].as_str().unwrap_or("unknown error");
                        return Err(Failure::Rejected(message.into()));
                    }
                    return Ok(());
                }
                (CLOSE, reply) => return Err(closed(&reply).into()),
                (PING, reply) => self.send(PONG, &reply)?,
                // Unrelated events or replies to earlier, timed-out requests.
                _ => {}
            }
        }
    }

    fn send(&mut self, opcode: u32, payload: &Value) -> io::Result<()> {
        write_frame(&mut self.pipe, opcode, payload)
    }

    /// Read one frame without blocking past `deadline`, so a stalled Discord
    /// client cannot hold the worker (and application exit) indefinitely.
    fn receive(&mut self, deadline: Instant) -> io::Result<(u32, Value)> {
        let mut header = [0; 8];
        self.read_by(&mut header, deadline)?;
        let opcode = u32::from_le_bytes(header[..4].try_into().unwrap());
        let length = u32::from_le_bytes(header[4..].try_into().unwrap()) as usize;
        if length > MAX_FRAME {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Discord sent an oversized frame",
            ));
        }
        let mut payload = vec![0; length];
        self.read_by(&mut payload, deadline)?;
        let payload = serde_json::from_slice(&payload)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        Ok((opcode, payload))
    }

    fn read_by(&mut self, mut buffer: &mut [u8], deadline: Instant) -> io::Result<()> {
        while !buffer.is_empty() {
            let available = self.available()?;
            if available == 0 {
                if Instant::now() >= deadline {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "Discord did not reply",
                    ));
                }
                thread::sleep(POLL);
                continue;
            }
            let count = buffer.len().min(available);
            self.pipe.read_exact(&mut buffer[..count])?;
            buffer = &mut buffer[count..];
        }
        Ok(())
    }

    fn available(&self) -> io::Result<usize> {
        let mut available = 0u32;
        // SAFETY: The handle belongs to `self.pipe`, which outlives the call.
        // Only the byte count is requested, written to a live local.
        unsafe {
            PeekNamedPipe(
                HANDLE(self.pipe.as_raw_handle()),
                None,
                0,
                None,
                Some(&mut available),
                None,
            )
        }
        .map_err(io::Error::from)?;
        Ok(available as usize)
    }
}

fn closed(reply: &Value) -> io::Error {
    let message = reply["message"].as_str().unwrap_or("connection closed");
    io::Error::new(
        io::ErrorKind::ConnectionAborted,
        format!("Discord closed the connection: {message}"),
    )
}

fn write_frame(pipe: &mut impl Write, opcode: u32, payload: &Value) -> io::Result<()> {
    let body = serde_json::to_vec(payload)?;
    let mut frame = Vec::with_capacity(8 + body.len());
    frame.extend_from_slice(&opcode.to_le_bytes());
    frame.extend_from_slice(&(body.len() as u32).to_le_bytes());
    frame.extend_from_slice(&body);
    // One write keeps the frame together on the pipe.
    pipe.write_all(&frame)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::windows::io::FromRawHandle;
    use windows::{
        Win32::{
            Storage::FileSystem::PIPE_ACCESS_DUPLEX,
            System::Pipes::{
                ConnectNamedPipe, CreateNamedPipeW, PIPE_READMODE_BYTE, PIPE_TYPE_BYTE, PIPE_WAIT,
            },
        },
        core::HSTRING,
    };

    /// A single-instance pipe server standing in for the Discord client.
    fn server(name: &str) -> File {
        // SAFETY: The name is a terminated UTF-16 string that outlives the call.
        // No security attributes are passed.
        let handle = unsafe {
            CreateNamedPipeW(
                &HSTRING::from(name),
                PIPE_ACCESS_DUPLEX,
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT,
                1,
                64 * 1024,
                64 * 1024,
                0,
                None,
            )
        };
        assert!(!handle.is_invalid(), "{}", io::Error::last_os_error());
        // SAFETY: CreateNamedPipeW returned a valid handle that nothing else owns.
        unsafe { File::from_raw_handle(handle.0) }
    }

    fn read_frame(pipe: &mut File) -> (u32, Value) {
        let mut header = [0; 8];
        pipe.read_exact(&mut header).unwrap();
        let length = u32::from_le_bytes(header[4..].try_into().unwrap()) as usize;
        let mut body = vec![0; length];
        pipe.read_exact(&mut body).unwrap();
        (
            u32::from_le_bytes(header[..4].try_into().unwrap()),
            serde_json::from_slice(&body).unwrap(),
        )
    }

    #[test]
    fn handshakes_answers_pings_and_reports_rejections_and_disconnects() {
        let prefix = format!(
            r"\\.\pipe\media-flyout-test-{}-{:?}-",
            std::process::id(),
            thread::current().id()
        )
        .replace(['(', ')'], "");
        // Nothing listens on index 0, so the client must move on to index 1.
        let mut pipe = server(&format!("{prefix}1"));
        let peer = thread::spawn(move || {
            // SAFETY: Waits for the client on the pipe owned by this thread.
            let _ = unsafe { ConnectNamedPipe(HANDLE(pipe.as_raw_handle()), None) };
            let (opcode, hello) = read_frame(&mut pipe);
            assert_eq!(opcode, HANDSHAKE);
            assert_eq!(hello, json!({ "v": 1, "client_id": "42" }));
            write_frame(&mut pipe, FRAME, &json!({ "evt": "READY", "nonce": null })).unwrap();

            let (_, request) = read_frame(&mut pipe);
            assert_eq!(request["cmd"], "SET_ACTIVITY");
            assert_eq!(request["args"]["pid"], std::process::id());
            assert_eq!(request["args"]["activity"]["details"], "Song");
            write_frame(&mut pipe, PING, &json!({ "n": 7 })).unwrap();
            write_frame(&mut pipe, FRAME, &json!({ "evt": null, "nonce": "0" })).unwrap();
            write_frame(
                &mut pipe,
                FRAME,
                &json!({ "evt": null, "nonce": request["nonce"] }),
            )
            .unwrap();
            assert_eq!(read_frame(&mut pipe), (PONG, json!({ "n": 7 })));

            let (_, request) = read_frame(&mut pipe);
            assert!(request["args"].get("activity").is_none());
            write_frame(
                &mut pipe,
                FRAME,
                &json!({
                    "evt": "ERROR",
                    "nonce": request["nonce"],
                    "data": { "message": "bad field" },
                }),
            )
            .unwrap();
            read_frame(&mut pipe);
            // Dropping the pipe disconnects the client mid-request.
        });

        let mut connection = Connection::open(&prefix, "42").expect("connects");
        assert!(
            connection
                .set_activity(Some(json!({ "details": "Song" })))
                .is_ok()
        );
        assert!(matches!(
            connection.set_activity(None),
            Err(Failure::Rejected(message)) if message == "bad field"
        ));
        let result = connection.set_activity(None);
        peer.join().unwrap();
        assert!(matches!(result, Err(Failure::Disconnected(_))));
    }

    #[test]
    fn reports_missing_discord_as_not_found() {
        let error = Connection::open(r"\\.\pipe\media-flyout-test-absent-", "1")
            .err()
            .expect("no server");
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
    }
}
