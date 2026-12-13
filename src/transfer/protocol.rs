//! SFTP v3 framing, attributes, requests and negotiated OpenSSH extensions.
use super::{check_deadline, download::Temporary, fault, transport, ErrorCode, Fault};
use std::io::{Read, Write};
use std::time::Instant;

pub(super) const POSIX_RENAME: &[u8] = b"posix-rename@openssh.com";
const MAX_PACKET: usize = 256 * 1024;
pub(super) const READ: u32 = 1;
pub(super) const WRITE: u32 = 2;
pub(super) const CREATE: u32 = 8;
pub(super) const EXCLUSIVE: u32 = 32;

pub(super) fn u32_bytes(data: &mut Vec<u8>, value: u32) {
    data.extend(value.to_be_bytes());
}
pub(super) fn string(data: &mut Vec<u8>, value: &[u8]) {
    u32_bytes(data, value.len() as u32);
    data.extend(value);
}

pub(super) struct Decoder<'a>(pub(super) &'a [u8]);
impl<'a> Decoder<'a> {
    /// Returns the file type bits and the size, when the server sent one.
    pub(super) fn attributes(&mut self) -> Result<(u32, Option<u64>), Fault> {
        let (mode, size) = self.mode_and_size()?;
        Ok((mode.unwrap_or(0) & 0o170000, size))
    }
    /// Returns the full mode and the size, each when the server sent one.
    fn mode_and_size(&mut self) -> Result<(Option<u32>, Option<u64>), Fault> {
        let flags = self.number()?;
        if flags & !0x8000000f != 0 {
            return Err(transport("unsupported attribute flags"));
        }
        let size = if flags & 1 != 0 {
            Some(u64::from_be_bytes(self.take(8)?.try_into().unwrap()))
        } else {
            None
        };
        if flags & 2 != 0 {
            self.take(8)?;
        }
        let mode = if flags & 4 != 0 {
            Some(self.number()?)
        } else {
            None
        };
        if flags & 8 != 0 {
            self.take(8)?;
        }
        if flags & 0x80000000 != 0 {
            let count = self.number()?;
            for _ in 0..count {
                self.string()?;
                self.string()?;
            }
        }
        Ok((mode, size))
    }
    pub(super) fn take(&mut self, n: usize) -> Result<&'a [u8], Fault> {
        if n > self.0.len() {
            return Err(transport("truncated packet"));
        }
        let (value, rest) = self.0.split_at(n);
        self.0 = rest;
        Ok(value)
    }
    pub(super) fn number(&mut self) -> Result<u32, Fault> {
        Ok(u32::from_be_bytes(self.take(4)?.try_into().unwrap()))
    }
    pub(super) fn string(&mut self) -> Result<&'a [u8], Fault> {
        let n = self.number()? as usize;
        self.take(n)
    }
}

pub(super) struct Packet {
    pub(super) kind: u8,
    pub(super) body: Vec<u8>,
}
impl Packet {
    pub(super) fn attributes(&self) -> Result<(u32, Option<u64>), Fault> {
        if self.kind != 105 {
            return Err(self.error("stat"));
        }
        Decoder(&self.body).attributes()
    }
    /// Access permission bits (0777), when the server reported a mode.
    pub(super) fn permissions(&self) -> Result<Option<u32>, Fault> {
        if self.kind != 105 {
            return Err(self.error("stat"));
        }
        Ok(Decoder(&self.body)
            .mode_and_size()?
            .0
            .map(|mode| mode & 0o777))
    }
    pub(super) fn file_type(&self) -> Result<u32, Fault> {
        Ok(self.attributes()?.0)
    }
    pub(super) fn status(&self) -> Result<(u32, String), Fault> {
        if self.kind != 101 {
            return Err(transport("expected STATUS response"));
        }
        let mut data = Decoder(&self.body);
        let code = data.number()?;
        let message = String::from_utf8_lossy(data.string()?).into_owned();
        Ok((code, message))
    }
    pub(super) fn error(&self, operation: &str) -> Fault {
        match self.status() {
            Ok((code, message)) => fault(
                ErrorCode::Remote,
                format!("SFTP {operation} failed (status {code}): {message}"),
            ),
            Err(e) => e,
        }
    }
    pub(super) fn ok(&self, operation: &str) -> Result<(), Fault> {
        if self.status()?.0 == 0 {
            Ok(())
        } else {
            Err(self.error(operation))
        }
    }
    /// Checks for a regular file and returns its reported size, if any.
    pub(super) fn regular(&self) -> Result<Option<u64>, Fault> {
        let (kind, size) = self.attributes()?;
        if kind != 0o100000 {
            return Err(fault(
                ErrorCode::Validation,
                "remote path must be a regular file",
            ));
        }
        Ok(size)
    }
}
pub(super) struct Client<R, W> {
    pub(super) input: W,
    pub(super) posix_rename: bool,
    pub(super) deadline: Instant,
    pub(super) temporary: Temporary,
    output: R,
    pub(super) id: u32,
}
impl<R: Read, W: Write> Client<R, W> {
    pub(super) fn connect(input: W, output: R, deadline: Instant) -> Result<Self, Fault> {
        let mut client = Self {
            input,
            output,
            id: 0,
            posix_rename: false,
            deadline,
            temporary: Temporary::default(),
        };
        client.send(1, &3u32.to_be_bytes())?;
        let packet = client.receive()?;
        let mut version = Decoder(&packet.body);
        if packet.kind != 2 || version.number()? != 3 {
            return Err(transport("server must support SFTP version 3"));
        }
        while !version.0.is_empty() {
            let name = version.string()?;
            let value = version.string()?;
            client.posix_rename |= name == POSIX_RENAME && value == b"1";
        }
        Ok(client)
    }
    fn send(&mut self, kind: u8, body: &[u8]) -> Result<(), Fault> {
        check_deadline(self.deadline)?;
        self.input
            .write_all(&((body.len() + 1) as u32).to_be_bytes())
            .map_err(transport)?;
        self.input.write_all(&[kind]).map_err(transport)?;
        self.input.write_all(body).map_err(transport)?;
        self.input.flush().map_err(transport)
    }
    fn receive(&mut self) -> Result<Packet, Fault> {
        let mut length = [0; 4];
        self.output.read_exact(&mut length).map_err(transport)?;
        let length = u32::from_be_bytes(length) as usize;
        if !(1..=MAX_PACKET).contains(&length) {
            return Err(transport("invalid packet length"));
        }
        let mut data = vec![0; length];
        self.output.read_exact(&mut data).map_err(transport)?;
        Ok(Packet {
            kind: data[0],
            body: data[1..].to_vec(),
        })
    }
    /// Sends a request without waiting for its response; returns its ID.
    pub(super) fn send_request(&mut self, kind: u8, body: &[u8]) -> Result<u32, Fault> {
        self.id = self.id.wrapping_add(1);
        let mut data = self.id.to_be_bytes().to_vec();
        data.extend(body);
        self.send(kind, &data)?;
        Ok(self.id)
    }
    /// Receives the next response and strips its request ID.
    pub(super) fn reply(&mut self) -> Result<(u32, Packet), Fault> {
        let mut packet = self.receive()?;
        let mut response = Decoder(&packet.body);
        let id = response.number()?;
        packet.body = response.0.to_vec();
        Ok((id, packet))
    }
    pub(super) fn request(&mut self, kind: u8, body: &[u8]) -> Result<Packet, Fault> {
        let id = self.send_request(kind, body)?;
        let (reply, packet) = self.reply()?;
        if reply != id {
            return Err(transport("response ID mismatch"));
        }
        Ok(packet)
    }
    pub(super) fn stat(&mut self, kind: u8, value: &[u8]) -> Result<Packet, Fault> {
        let mut data = Vec::new();
        string(&mut data, value);
        self.request(kind, &data)
    }
    pub(super) fn open(&mut self, path: &str, flags: u32) -> Result<Vec<u8>, Fault> {
        let mut data = Vec::new();
        string(&mut data, path.as_bytes());
        u32_bytes(&mut data, flags);
        // New uploads are private; no source permissions/timestamps are copied.
        u32_bytes(&mut data, if flags & CREATE != 0 { 4 } else { 0 });
        if flags & CREATE != 0 {
            u32_bytes(&mut data, 0o600);
        }
        let packet = self.request(3, &data)?;
        if packet.kind != 102 {
            return Err(packet.error("open"));
        }
        Ok(Decoder(&packet.body).string()?.to_vec())
    }
}
