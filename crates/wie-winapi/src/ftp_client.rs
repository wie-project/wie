//! Minimal FTP client for `wininet.dll`'s `INTERNET_SERVICE_FTP` surface.
//!
//! Scope: the classic RFC 959 control channel — login, `TYPE I`, `PASV`/`EPSV`
//! data connections, and the file/directory verbs `wininet` exposes. Not in
//! scope: FTPS (that needs a TLS upgrade on the control channel, and rustls
//! offers no `AUTH TLS` server-side exchange here), active mode, and MLSD.
//!
//! The one deliberate deviation is the data-connection address. A `227` reply
//! names the address the *server* thinks it is reachable at, which is wrong
//! behind NAT and wrong for a server bound to a wildcard. This client uses the
//! control connection's peer address, falling back to the announced one only if
//! that fails — RFC 2577 §3.2's recommendation, and what every modern client
//! does.
use std::io::{BufReader, Read, Write};
use std::net::{IpAddr, SocketAddr, TcpStream, ToSocketAddrs};
use std::time::Duration;

use anyhow::Result;
use thiserror::Error;

use crate::http_client::{DEFAULT_FTP_PORT, HttpError, MAX_RESPONSE_BODY};

/// Control-channel read/write timeout.
const CONTROL_TIMEOUT: Duration = Duration::from_secs(30);
/// Data-channel read/write timeout.
const DATA_TIMEOUT: Duration = Duration::from_secs(60);
/// User name used when the URL names none.
const ANONYMOUS_USER: &str = "anonymous";
/// Password used when the URL names none.
const ANONYMOUS_PASSWORD: &str = "anonymous@wie.invalid";
/// Cap on a single control-channel reply line.
const MAX_REPLY_LINE: usize = 4096;

/// FTP failures, with the reply codes the `wininet` layer maps onto its own
/// `ERROR_INTERNET_*` numbering.
#[derive(Debug, Error)]
pub(crate) enum FtpError {
    /// The server rejected the login.
    #[error("FTP login to {0} refused: {1}")]
    LoginRefused(String, String),
    /// The server answered a command with an unexpected code.
    #[error("FTP command {0} answered {1}: {2}")]
    UnexpectedReply(String, u16, String),
    /// The reply could not be parsed at all.
    #[error("FTP protocol error: {0}")]
    Protocol(String),
    /// A control- or data-channel failure.
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

/// One control-channel reply: a numeric code and its text.
#[derive(Debug, Clone)]
pub(crate) struct FtpReply {
    /// The three-digit reply code.
    pub(crate) code: u16,
    /// The reply text, with continuation markers and the code stripped.
    pub(crate) text: String,
}

/// A logged-in FTP control connection.
#[derive(Debug)]
pub(crate) struct FtpSession {
    /// The control channel. Reads come from the buffer; writes go through
    /// `get_mut`, so one `TcpStream` serves both directions.
    control: BufReader<TcpStream>,
    /// The address the data connection is opened to (see the module docs).
    peer: SocketAddr,
    /// Whether the control connection runs over IPv4, which decides
    /// `PASV` versus `EPSV`.
    ipv4_control: bool,
}

impl FtpSession {
    /// Connect and log in.
    ///
    /// A missing user name logs in anonymously, which is what `ftp://host/path`
    /// means. The greeting must be `2xx` and the login must finish in `2xx`, or
    /// the connection is refused — a partially logged-in session is never
    /// handed back.
    pub(crate) fn connect(
        host: &str,
        port: u16,
        user: Option<&str>,
        password: Option<&str>,
    ) -> Result<Self> {
        let port = if port == 0 { DEFAULT_FTP_PORT } else { port };
        let addresses = (host, port)
            .to_socket_addrs()
            .map_err(|e| HttpError::Connect(format!("{host}:{port}"), e))?;
        let mut last_error = None;
        let mut control = None;
        for address in addresses {
            match TcpStream::connect_timeout(&address, CONTROL_TIMEOUT) {
                Ok(stream) => {
                    control = Some(stream);
                    break;
                }
                Err(e) => last_error = Some(e),
            }
        }
        let Some(stream) = control else {
            let cause = last_error.unwrap_or_else(|| {
                std::io::Error::new(std::io::ErrorKind::NotFound, "no address to connect to")
            });
            return Err(HttpError::Connect(format!("{host}:{port}"), cause).into());
        };
        drop(stream.set_read_timeout(Some(CONTROL_TIMEOUT)));
        drop(stream.set_write_timeout(Some(CONTROL_TIMEOUT)));
        let peer = stream.peer_addr()?;
        let mut session = Self {
            control: BufReader::new(stream),
            peer,
            ipv4_control: peer.is_ipv4(),
        };
        let greeting = session.read_reply()?;
        if greeting.code / 100 != 2 {
            return Err(FtpError::UnexpectedReply(
                "greeting".to_owned(),
                greeting.code,
                greeting.text,
            )
            .into());
        }
        let user = user
            .filter(|name| !name.is_empty())
            .unwrap_or(ANONYMOUS_USER);
        let password = password.unwrap_or(ANONYMOUS_PASSWORD);
        let user_reply = session.command(&format!("USER {user}"))?;
        let logged_in = match user_reply.code {
            230 => user_reply,
            331 | 332 => session.command(&format!("PASS {password}"))?,
            _ => {
                return Err(FtpError::LoginRefused(
                    host.to_owned(),
                    format!("{} {}", user_reply.code, user_reply.text),
                )
                .into());
            }
        };
        if logged_in.code != 230 {
            return Err(FtpError::LoginRefused(
                host.to_owned(),
                format!("{} {}", logged_in.code, logged_in.text),
            )
            .into());
        }
        // Binary mode: the `wininet` file verbs are byte transfers, and TEXT
        // mode would rewrite line endings behind the guest's back.
        drop(session.command("TYPE I")?);
        Ok(session)
    }

    /// Send one command and read its reply.
    pub(crate) fn command(&mut self, line: &str) -> Result<FtpReply> {
        // A command must not carry CRLF of its own: that would let a caller
        // smuggle a second command onto the control channel.
        let line = line.replace(['\r', '\n'], "");
        self.control.get_mut().write_all(line.as_bytes())?;
        self.control.get_mut().write_all(b"\r\n")?;
        self.control.get_mut().flush()?;
        self.read_reply()
    }

    /// Read one (possibly multi-line) reply.
    fn read_reply(&mut self) -> Result<FtpReply> {
        let mut line = Vec::new();
        let read_len = self.read_line(&mut line)?;
        if read_len == 0 {
            return Err(FtpError::Protocol("control channel closed".to_owned()).into());
        }
        let first = String::from_utf8_lossy(&line).trim_end().to_owned();
        let code = first
            .get(..3)
            .and_then(|token| token.parse::<u16>().ok())
            .ok_or_else(|| FtpError::Protocol(format!("malformed reply {first:?}")))?;
        // `NNN-` opens a multi-line reply; it ends at a line starting `NNN `.
        let continued = first.as_bytes().get(3) == Some(&b'-');
        let mut text = first.get(4..).unwrap_or("").to_owned();
        if continued {
            loop {
                let mut next = Vec::new();
                let len = self.read_line(&mut next)?;
                if len == 0 {
                    break;
                }
                let next = String::from_utf8_lossy(&next).trim_end().to_owned();
                let terminator = next
                    .get(..3)
                    .and_then(|token| token.parse::<u16>().ok())
                    .is_some_and(|candidate| candidate == code)
                    && next.as_bytes().get(3) == Some(&b' ');
                text.push('\n');
                text.push_str(next.get(4..).unwrap_or(""));
                if terminator {
                    break;
                }
            }
        }
        Ok(FtpReply { code, text })
    }

    /// Read one CRLF-terminated line into `line`, bounded by [`MAX_REPLY_LINE`].
    fn read_line(&mut self, line: &mut Vec<u8>) -> Result<usize> {
        let mut window = [0_u8; 1];
        let mut total = 0;
        loop {
            let read_len = self.control.read(&mut window)?;
            if read_len == 0 {
                return Ok(total);
            }
            total = total.saturating_add(read_len);
            if let Some(byte) = window.first() {
                line.push(*byte);
            }
            if line.ends_with(b"\n") {
                return Ok(total);
            }
            if total > MAX_REPLY_LINE {
                return Err(FtpError::Protocol("reply line too long".to_owned()).into());
            }
        }
    }

    /// Require a `2xx` reply, mapping anything else to a protocol error.
    fn expect_ok(&mut self, command: &str) -> Result<FtpReply> {
        let reply = self.command(command)?;
        if reply.code / 100 == 2 {
            Ok(reply)
        } else {
            Err(FtpError::UnexpectedReply(command.to_owned(), reply.code, reply.text).into())
        }
    }

    /// Open a passive-mode data connection.
    ///
    /// `PASV` on an IPv4 control channel, `EPSV` on IPv6 (where `PASV`'s
    /// four-octet address cannot express the endpoint).
    fn open_data(&mut self, command: &str) -> Result<TcpStream> {
        let announced = if self.ipv4_control {
            self.passive_v4()?
        } else {
            self.passive_v6()?
        };
        // RFC 2577 §3.2: prefer the control connection's peer over the address
        // the server announced, which is frequently unroutable.
        let preferred = SocketAddr::new(self.peer.ip(), announced.port());
        let stream = match TcpStream::connect_timeout(&preferred, CONTROL_TIMEOUT) {
            Ok(stream) => stream,
            Err(_) => TcpStream::connect_timeout(&announced, CONTROL_TIMEOUT)?,
        };
        drop(stream.set_read_timeout(Some(DATA_TIMEOUT)));
        drop(stream.set_write_timeout(Some(DATA_TIMEOUT)));
        // The server answers the transfer command only after the data channel
        // exists, hence the order: open passive, connect, then command.
        let reply = self.command(command)?;
        if reply.code != 125 && reply.code != 150 {
            return Err(
                FtpError::UnexpectedReply(command.to_owned(), reply.code, reply.text).into(),
            );
        }
        Ok(stream)
    }

    /// `PASV` → the data endpoint.
    fn passive_v4(&mut self) -> Result<SocketAddr> {
        let reply = self.command("PASV")?;
        if reply.code != 227 {
            return Err(
                FtpError::UnexpectedReply("PASV".to_owned(), reply.code, reply.text).into(),
            );
        }
        // `227 Entering Passive Mode (h1,h2,h3,h4,p1,p2)`.
        let open = reply
            .text
            .find('(')
            .and_then(|start| reply.text.get(start.saturating_add(1)..))
            .and_then(|rest| rest.split(')').next());
        let Some(numbers) = open else {
            return Err(
                FtpError::Protocol(format!("227 without endpoint: {:?}", reply.text)).into(),
            );
        };
        let octets: Vec<u16> = numbers
            .split(',')
            .filter_map(|part| part.trim().parse::<u16>().ok())
            .collect();
        let [a, b, c, d, high, low] = octets.as_slice() else {
            return Err(FtpError::Protocol(format!("227 with bad endpoint {numbers:?}")).into());
        };
        let octet = |value: &u16| u8::try_from(*value).unwrap_or(0);
        let ip = IpAddr::from([octet(a), octet(b), octet(c), octet(d)]);
        let port = high.wrapping_mul(256).wrapping_add(*low);
        Ok(SocketAddr::new(ip, port))
    }

    /// `EPSV` → the data endpoint, on the control connection's own address.
    fn passive_v6(&mut self) -> Result<SocketAddr> {
        let reply = self.command("EPSV")?;
        if reply.code != 229 {
            return Err(
                FtpError::UnexpectedReply("EPSV".to_owned(), reply.code, reply.text).into(),
            );
        }
        // `229 Entering Extended Passive Mode (|||port|)`.
        let open = reply
            .text
            .find('(')
            .and_then(|start| reply.text.get(start.saturating_add(1)..))
            .and_then(|rest| rest.split(')').next());
        let Some(fields) = open else {
            return Err(
                FtpError::Protocol(format!("229 without endpoint: {:?}", reply.text)).into(),
            );
        };
        let port = fields
            .trim_matches('|')
            .parse::<u16>()
            .map_err(|_| FtpError::Protocol(format!("229 with bad endpoint {fields:?}")))?;
        Ok(SocketAddr::new(self.peer.ip(), port))
    }

    /// `RETR` a remote file into memory.
    pub(crate) fn retrieve(&mut self, path: &str) -> Result<Vec<u8>> {
        let mut data = self.open_data(&format!("RETR {path}"))?;
        let body = read_capped(&mut data)?;
        // Closing the data channel is what tells the server the transfer ended.
        drop(data.shutdown(std::net::Shutdown::Both));
        drop(self.expect_ok("RETR (completion)")?);
        Ok(body)
    }

    /// `STOR` `data` to a remote file.
    pub(crate) fn store(&mut self, path: &str, data: &[u8]) -> Result<()> {
        let mut data_conn = self.open_data(&format!("STOR {path}"))?;
        data_conn.write_all(data)?;
        data_conn.flush()?;
        drop(data_conn.shutdown(std::net::Shutdown::Both));
        drop(self.expect_ok("STOR (completion)")?);
        Ok(())
    }

    /// `CWD` into `path`.
    pub(crate) fn change_directory(&mut self, path: &str) -> Result<()> {
        drop(self.expect_ok(&format!("CWD {path}"))?);
        Ok(())
    }

    /// `PWD` — the server's idea of the current directory.
    pub(crate) fn working_directory(&mut self) -> Result<String> {
        let reply = self.expect_ok("PWD")?;
        // `257 "/pub" is the current directory`.
        if let Some(start) = reply.text.find('"')
            && let Some(end) = reply
                .text
                .get(start.saturating_add(1)..)
                .and_then(|rest| rest.find('"'))
        {
            return Ok(reply
                .text
                .get(start.saturating_add(1)..start.saturating_add(1).saturating_add(end))
                .unwrap_or("")
                .to_owned());
        }
        Ok(reply.text)
    }

    /// `MKD` a directory.
    pub(crate) fn make_directory(&mut self, path: &str) -> Result<()> {
        drop(self.expect_ok(&format!("MKD {path}"))?);
        Ok(())
    }

    /// `RMD` a directory.
    pub(crate) fn remove_directory(&mut self, path: &str) -> Result<()> {
        drop(self.expect_ok(&format!("RMD {path}"))?);
        Ok(())
    }

    /// `DELE` a file.
    pub(crate) fn remove_file(&mut self, path: &str) -> Result<()> {
        drop(self.expect_ok(&format!("DELE {path}"))?);
        Ok(())
    }

    /// `RNFR` + `RNTO`.
    pub(crate) fn rename(&mut self, from: &str, to: &str) -> Result<()> {
        drop(self.expect_ok(&format!("RNFR {from}"))?);
        drop(self.expect_ok(&format!("RNTO {to}"))?);
        Ok(())
    }

    /// A raw `command` with its reply text handed back — `FtpCommand`'s body.
    pub(crate) fn raw_command(&mut self, line: &str) -> Result<FtpReply> {
        self.command(line)
    }
}

/// Read a data connection to EOF, capped by the response-body limit.
fn read_capped(reader: &mut impl Read) -> Result<Vec<u8>> {
    let mut collected = Vec::new();
    let mut scratch = [0_u8; 16 * 1024];
    loop {
        let read_len = reader.read(&mut scratch)?;
        if read_len == 0 {
            return Ok(collected);
        }
        let chunk = scratch.get(..read_len).unwrap_or(&scratch);
        collected.extend_from_slice(chunk);
        if collected.len() > MAX_RESPONSE_BODY {
            return Err(
                FtpError::Protocol(format!("transfer exceeds {MAX_RESPONSE_BODY} bytes")).into(),
            );
        }
    }
}
