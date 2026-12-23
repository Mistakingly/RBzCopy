//! One RBz per settings folder. Two would each save their own tabs and
//! bookmarks over the other's, so starting RBz again shows the window that
//! is already open instead.
//!
//! The first RBz holds a lock on `rbz.lock` for as long as it runs; the
//! system lets go of it even after a crash. It also listens on a free port
//! on this computer, written to `instance.txt` with a secret next to it, and
//! a second RBz sends the addresses it was given there.

use std::fs::{File, TryLockError};
use std::io::{Read, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::path::Path;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use iced::futures::channel::mpsc::{UnboundedReceiver, UnboundedSender, unbounded};
use iced::futures::{Stream, StreamExt};

/// Given to the RBz that Restart starts, which has to wait for the old one
/// to close rather than hand over to it.
pub const RESTART_ARG: &str = "--after-restart";

const RESTART_WAIT: Duration = Duration::from_secs(15);
/// How long to try to reach the first RBz, which may still be starting.
const HAND_OVER_WAIT: Duration = Duration::from_secs(4);
const IO_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_REQUEST: u64 = 64 * 1024;

#[derive(Debug, PartialEq, Eq)]
pub enum Claim {
    /// This is the only RBz (or that can't be told).
    First,
    /// The RBz already open took over; this one should quit.
    HandedOver,
    /// Another RBz has the folder but doesn't answer.
    Refused,
}

/// Makes this the one RBz of its settings folder, or passes `urls` on to
/// the one already open.
pub fn claim(urls: &[String]) -> Claim {
    let Some(dir) = crate::config_dir() else {
        return Claim::First;
    };
    let wait = if std::env::args().any(|a| a == RESTART_ARG) {
        RESTART_WAIT
    } else {
        Duration::ZERO
    };
    claim_in(&dir, urls, wait)
}

fn claim_in(dir: &Path, urls: &[String], wait: Duration) -> Claim {
    let _ = std::fs::create_dir_all(dir);
    let lock = match File::create(dir.join("rbz.lock")) {
        Ok(file) => file,
        Err(err) => {
            eprintln!("rbz: no lock file: {err}");
            return Claim::First;
        }
    };
    let address = dir.join("instance.txt");
    let start = Instant::now();
    loop {
        match lock.try_lock() {
            Ok(()) => {
                // Held until the process ends.
                static LOCK: OnceLock<File> = OnceLock::new();
                let _ = LOCK.set(lock);
                if let Err(err) = listen(&address) {
                    eprintln!("rbz: can't listen for a second RBz: {err}");
                }
                return Claim::First;
            }
            Err(TryLockError::Error(err)) => {
                eprintln!("rbz: can't lock the settings folder: {err}");
                return Claim::First;
            }
            Err(TryLockError::WouldBlock) if start.elapsed() < wait => {}
            Err(TryLockError::WouldBlock) => {
                if hand_over(&address, urls).is_some() {
                    eprintln!("rbz: already open; showing that window");
                    return Claim::HandedOver;
                }
                if start.elapsed() > wait + HAND_OVER_WAIT {
                    eprintln!("rbz: another RBz is open but doesn't answer");
                    return Claim::Refused;
                }
            }
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Sends `urls` to the RBz listening at `address`; `None` if it didn't
/// confirm.
fn hand_over(address: &Path, urls: &[String]) -> Option<()> {
    let text = std::fs::read_to_string(address).ok()?;
    let (port, secret) = text.trim().split_once(' ')?;
    let port: u16 = port.parse().ok()?;
    let mut stream =
        TcpStream::connect_timeout(&(Ipv4Addr::LOCALHOST, port).into(), IO_TIMEOUT).ok()?;
    stream.set_read_timeout(Some(IO_TIMEOUT)).ok()?;
    stream.set_write_timeout(Some(IO_TIMEOUT)).ok()?;
    let request = format!("{secret}\n{}", urls.join("\n"));
    stream.write_all(request.as_bytes()).ok()?;
    stream.shutdown(std::net::Shutdown::Write).ok()?;
    let mut answer = String::new();
    stream.take(16).read_to_string(&mut answer).ok()?;
    (answer == "ok").then_some(())
}

fn listen(address: &Path) -> std::io::Result<()> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    let secret = secret();
    std::fs::write(
        address,
        format!("{} {secret}\n", listener.local_addr()?.port()),
    )?;
    std::thread::Builder::new()
        .name("rbz-instance".into())
        .spawn(move || {
            for stream in listener.incoming().flatten() {
                if let Some(urls) = receive(stream, &secret) {
                    let _ = channel().0.unbounded_send(urls);
                }
            }
        })?;
    Ok(())
}

/// Reads one request; `None` unless it knows the secret.
fn receive(mut stream: TcpStream, secret: &str) -> Option<Vec<String>> {
    stream.set_read_timeout(Some(IO_TIMEOUT)).ok()?;
    stream.set_write_timeout(Some(IO_TIMEOUT)).ok()?;
    let mut text = String::new();
    (&stream).take(MAX_REQUEST).read_to_string(&mut text).ok()?;
    let mut lines = text.lines();
    if lines.next() != Some(secret) {
        return None;
    }
    let urls = lines
        .filter(|l| l.starts_with("http://") || l.starts_with("https://"))
        .map(str::to_string)
        .collect();
    stream.write_all(b"ok").ok()?;
    Some(urls)
}

/// 32 random hex characters. std's hasher keys come from the system's random
/// source, which is plenty for a secret that never leaves this computer.
fn secret() -> String {
    use std::hash::{BuildHasher, RandomState};
    (0..2u8)
        .map(|i| format!("{:016x}", RandomState::new().hash_one(i)))
        .collect()
}

type Requests = (
    UnboundedSender<Vec<String>>,
    Mutex<Option<UnboundedReceiver<Vec<String>>>>,
);

fn channel() -> &'static Requests {
    static CHANNEL: OnceLock<Requests> = OnceLock::new();
    CHANNEL.get_or_init(|| {
        let (tx, rx) = unbounded();
        (tx, Mutex::new(Some(rx)))
    })
}

/// The addresses other RBz processes were started with, one item for each
/// time RBz is started again (empty when it was given none).
pub fn requests() -> impl Stream<Item = Vec<String>> {
    let rx = channel().1.lock().ok().and_then(|mut rx| rx.take());
    iced::futures::stream::iter(rx).flatten()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_second_rbz_hands_over_to_the_first() {
        let dir = std::env::temp_dir().join(format!("rbz-instance-{}", std::process::id()));
        let urls = ["https://example.com/a", "file:///etc/passwd"].map(String::from);
        assert_eq!(claim_in(&dir, &[], Duration::ZERO), Claim::First);
        assert_eq!(claim_in(&dir, &urls, Duration::ZERO), Claim::HandedOver);

        let mut requests = Box::pin(requests());
        let got = iced::futures::executor::block_on(requests.next());
        assert_eq!(got, Some(vec!["https://example.com/a".to_string()]));

        // Someone who doesn't know the secret is ignored.
        let address = dir.join("instance.txt");
        let text = std::fs::read_to_string(&address).unwrap();
        let port = text.split(' ').next().unwrap();
        let wrong = dir.join("wrong.txt");
        std::fs::write(&wrong, format!("{port} nope\n")).unwrap();
        assert_eq!(hand_over(&wrong, &urls), None);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
