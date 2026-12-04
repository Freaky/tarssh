use std::net::SocketAddr;
use std::time::{Duration, Instant};

use clap::Parser;
use futures::stream::{self, SelectAll, StreamExt};
use log::LevelFilter;
use log::{error, info, warn};
use tokio::net::{TcpSocket, TcpStream};
use tokio::time::sleep;
use tokio_stream::wrappers::{IntervalStream, TcpListenerStream};

mod elapsed;
#[cfg(all(target_os = "linux", feature = "sandbox"))]
mod linux_sandbox;
mod peer_addr;
mod random_banner;
mod retain_unordered;

use crate::elapsed::Elapsed;
use crate::peer_addr::PeerAddr;
use crate::random_banner::{
    RandomBanner, DEFAULT_MAX_LINE_LENGTH, MAX_LINE_LENGTH, MIN_LINE_LENGTH,
};
use crate::retain_unordered::RetainUnordered;

#[cfg(all(unix, not(target_os = "linux"), feature = "sandbox"))]
use rusty_sandbox::Sandbox;

#[cfg(all(unix, feature = "drop_privs"))]
use privdrop::PrivDrop;

#[cfg(all(unix, feature = "drop_privs"))]
use std::path::PathBuf;

#[cfg(all(unix, feature = "drop_privs"))]
use std::ffi::OsString;

static BANNER: &[u8] = b"My name is Yon Yonson,\r\n\
    I live in Wisconsin.\r\n\
    I work in a lumber yard there.\r\n\
    The people I meet as\r\n\
    I walk down the street,\r\n\
    They say \"Hello!\"\r\n\
    I say \"Hello!\"\r\n\
    They say \"What's your name.\"\r\n\
    I say: ";

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
enum BannerMode {
    /// Fixed Yon Yonson poem (upstream default)
    Yon,
    /// Endlessh-style random printable ASCII lines
    Random,
}

impl std::fmt::Display for BannerMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            BannerMode::Yon => f.write_str("yon"),
            BannerMode::Random => f.write_str("random"),
        }
    }
}

#[derive(Debug, Parser)]
#[command(name = "tarssh", about = "A SSH tarpit server", version)]
struct Config {
    /// Listen address(es) to bind to
    #[arg(short = 'l', long = "listen", default_value = "0.0.0.0:2222")]
    listen: Vec<SocketAddr>,
    /// Best-effort connection limit
    #[arg(short = 'c', long = "max-clients", default_value = "4096")]
    max_clients: std::num::NonZeroU32,
    /// Seconds between responses
    #[arg(short = 'd', long = "delay", default_value = "10")]
    delay: std::num::NonZeroU16,
    /// Socket write timeout
    #[arg(short = 't', long = "timeout", default_value = "30")]
    timeout: u16,
    /// Banner mode (yon: fixed poem; random: endlessh-style random lines)
    #[arg(long = "banner", value_enum, default_value = "yon")]
    banner: BannerMode,
    /// Maximum line length in bytes including CRLF (3..=255, random mode only)
    #[arg(
        long = "max-line-length",
        default_value_t = DEFAULT_MAX_LINE_LENGTH,
        value_parser = clap::value_parser!(u8).range(i64::from(MIN_LINE_LENGTH)..=i64::from(MAX_LINE_LENGTH))
    )]
    max_line_length: u8,
    /// Verbose level (repeat for more verbosity)
    #[arg(short = 'v', long = "verbose", action = clap::ArgAction::Count)]
    verbose: u8,
    /// Disable timestamps in logs
    #[arg(long)]
    disable_log_timestamps: bool,
    /// Disable module name in logs (e.g. "tarssh")
    #[arg(long)]
    disable_log_ident: bool,
    /// Disable log level in logs (e.g. "info")
    #[arg(long)]
    disable_log_level: bool,
    /// Linux sandbox (Landlock + seccomp), applied after the listeners are open
    #[cfg(all(target_os = "linux", feature = "sandbox"))]
    #[arg(long = "linux-sandbox", value_enum, default_value = "strict")]
    linux_sandbox: linux_sandbox::Mode,
    #[cfg(all(unix, feature = "drop_privs"))]
    #[command(flatten)]
    #[cfg(all(unix, feature = "drop_privs"))]
    privdrop: PrivDropConfig,
}

#[cfg(all(unix, feature = "drop_privs"))]
#[derive(Debug, clap::Args)]
struct PrivDropConfig {
    /// Run as this user and their primary group
    #[arg(short = 'u', long = "user")]
    user: Option<OsString>,
    /// Run as this group
    #[arg(short = 'g', long = "group")]
    group: Option<OsString>,
    /// Chroot to this directory
    #[arg(long = "chroot")]
    chroot: Option<PathBuf>,
}

#[derive(Debug)]
struct Connection {
    sock: TcpStream, // 24b
    peer: PeerAddr,  // 18b, down from 32b
    start: Elapsed,  // 4b, a decisecond duration since the daemon epoch, down from 16b
    bytes: u64,      // 8b, bytes written
    failed: u16,     // 2b, writes failed on WOULDBLOCK
} // 56 bytes

fn errx<M: AsRef<str>>(code: i32, message: M) -> ! {
    error!("{}", message.as_ref());
    std::process::exit(code);
}

async fn listen_socket(addr: SocketAddr) -> std::io::Result<TcpListenerStream> {
    let sock = match addr {
        SocketAddr::V4(_) => TcpSocket::new_v4()?,
        SocketAddr::V6(_) => TcpSocket::new_v6()?,
    };

    sock.set_recv_buffer_size(1)
        .unwrap_or_else(|err| warn!("set_recv_buffer_size(), error: {}", err));
    sock.set_send_buffer_size(32)
        .unwrap_or_else(|err| warn!("set_send_buffer_size(), error: {}", err));

    // From mio:
    // On platforms with Berkeley-derived sockets, this allows to quickly
    // rebind a socket, without needing to wait for the OS to clean up the
    // previous one.
    //
    // On Windows, this allows rebinding sockets which are actively in use,
    // which allows “socket hijacking”, so we explicitly don't set it here.
    // https://docs.microsoft.com/en-us/windows/win32/winsock/using-so-reuseaddr-and-so-exclusiveaddruse
    #[cfg(not(windows))]
    sock.set_reuseaddr(true)?;

    sock.bind(addr)?;
    sock.listen(1024).map(TcpListenerStream::new)
}

/// systemd socket activation (sd_listen_fds): if systemd passed us listening
/// sockets, use them instead of binding, so tarssh never needs privilege to
/// listen on port 22. Returns None when not socket-activated.
#[cfg(unix)]
fn activated_listeners() -> Option<Vec<TcpListenerStream>> {
    use std::os::unix::io::FromRawFd;
    let pid: u32 = std::env::var("LISTEN_PID").ok()?.parse().ok()?;
    let n: i32 = std::env::var("LISTEN_FDS").ok()?.parse().ok()?;
    std::env::remove_var("LISTEN_PID");
    std::env::remove_var("LISTEN_FDS");
    std::env::remove_var("LISTEN_FDNAMES");
    if pid != std::process::id() || n < 1 {
        return None;
    }
    let mut out = Vec::new();
    for fd in 3..3 + n {
        // SAFETY: systemd hands us these descriptors (SD_LISTEN_FDS_START = 3)
        // and nothing else in this process owns them.
        let std_listener = unsafe { std::net::TcpListener::from_raw_fd(fd) };
        let addr = std_listener
            .local_addr()
            .unwrap_or_else(|e| errx(exitcode::OSERR, format!("activated fd {}: {}", fd, e)));
        std_listener
            .set_nonblocking(true)
            .unwrap_or_else(|e| errx(exitcode::OSERR, format!("activated fd {}: {}", fd, e)));
        let l = tokio::net::TcpListener::from_std(std_listener)
            .unwrap_or_else(|e| errx(exitcode::OSERR, format!("activated fd {}: {}", fd, e)));
        info!("listen, addr: {}, activated: true", addr);
        out.push(TcpListenerStream::new(l));
    }
    Some(out)
}

#[cfg(not(unix))]
fn activated_listeners() -> Option<Vec<TcpListenerStream>> {
    None
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let opt = Config::parse();

    let max_clients = u32::from(opt.max_clients) as usize;
    let delay = Duration::from_secs(u16::from(opt.delay) as u64);
    let timeout = Duration::from_secs(opt.timeout as u64);
    let max_line_length = opt.max_line_length;
    let log_level = match opt.verbose {
        0 => LevelFilter::Off,
        1 => LevelFilter::Info,
        2 => LevelFilter::Debug,
        _ => LevelFilter::Trace,
    };

    env_logger::Builder::from_default_env()
        .filter(None, log_level)
        .format_timestamp(if opt.disable_log_timestamps {
            None
        } else {
            Some(env_logger::fmt::TimestampPrecision::Millis)
        })
        .format_module_path(!opt.disable_log_ident)
        .format_level(!opt.disable_log_level)
        .init();

    info!(
        "init, pid: {}, version: {}",
        std::process::id(),
        env!("CARGO_PKG_VERSION")
    );

    let startup = Instant::now();

    // Seed before privdrop and Landlock (Landlock forbids opening files afterwards).
    let mut random_banner = match opt.banner {
        BannerMode::Yon => None,
        BannerMode::Random => Some(RandomBanner::from_os_seed()),
    };

    let mut listeners = if let Some(l) = activated_listeners() {
        l.into_iter().collect::<SelectAll<_>>()
    } else {
        stream::iter(opt.listen.iter())
            .then(|addr| async move {
                match listen_socket(*addr).await {
                    Ok(listener) => {
                        info!("listen, addr: {}", addr);
                        listener
                    }
                    Err(err) => {
                        errx(
                            exitcode::OSERR,
                            format!("listen, addr: {}, error: {}", addr, err),
                        );
                    }
                }
            })
            .collect::<SelectAll<_>>()
            .await
    };

    #[cfg(all(unix, feature = "drop_privs"))]
    {
        if opt.privdrop.user.is_some()
            || opt.privdrop.group.is_some()
            || opt.privdrop.chroot.is_some()
        {
            let mut pd = PrivDrop::default();
            if let Some(path) = opt.privdrop.chroot {
                info!("privdrop, chroot: {}", path.display());
                pd = pd.chroot(path);
            }

            if let Some(user) = opt.privdrop.user {
                info!("privdrop, user: {}", user.to_string_lossy());
                pd = pd.user(user);
            }

            if let Some(group) = opt.privdrop.group {
                info!("privdrop, group: {}", group.to_string_lossy());
                pd = pd.group(group);
            }

            pd.apply()
                .unwrap_or_else(|err| errx(exitcode::OSERR, format!("privdrop, error: {}", err)));

            info!("privdrop, enabled: true");
        } else {
            info!("privdrop, enabled: false");
        }
    }

    #[cfg(all(unix, not(target_os = "linux"), feature = "sandbox"))]
    {
        let sandboxed = Sandbox::new().sandbox_this_process().is_ok();
        info!("sandbox, enabled: {}", sandboxed);
    }

    #[cfg(all(target_os = "linux", feature = "sandbox"))]
    match linux_sandbox::apply(opt.linux_sandbox) {
        Ok(summary) => info!("sandbox, {}", summary),
        Err(e) => errx(exitcode::OSERR, format!("sandbox, error: {}", e)),
    }

    info!(
        "start, servers: {}, max_clients: {}, delay: {}s, timeout: {}s, banner: {}, max_line_length: {}",
        listeners.len(),
        opt.max_clients,
        delay.as_secs(),
        timeout.as_secs(),
        opt.banner,
        opt.max_line_length
    );

    let max_tick = delay.as_secs() as usize;
    let mut last_tick = 0;
    let mut num_clients = 0;
    let mut total_clients: u64 = 0;
    let mut bytes: u64 = 0;
    let mut line_buf = [0u8; MAX_LINE_LENGTH as usize];

    let mut slots: Box<[Vec<Connection>]> = std::iter::repeat_with(Vec::new)
        .take(max_tick)
        .collect::<Vec<Vec<_>>>()
        .into_boxed_slice();

    let timer = IntervalStream::new(tokio::time::interval(Duration::from_secs(1)));
    let mut ticker = stream::iter(0..max_tick).cycle().zip(timer);
    let mut signals = signal_stream();

    loop {
        tokio::select! {
            Some(signal) = signals.next() => {
                let action = match signal {
                    "INFO" | "HUP" | "USR1" => "info",
                    _ => "shutdown",
                };
                info!(
                    "{}, pid: {}, signal: {}, uptime: {:.2?}, clients: {}, total: {}, bytes: {}",
                    action,
                    std::process::id(),
                    signal,
                    startup.elapsed(),
                    num_clients,
                    total_clients,
                    bytes
                );
                if action != "info" {
                    break;
                }
            }
            Some((tick, _)) = ticker.next() => {
                last_tick = tick;
                slots[tick].retain_unordered(|connection| {
                    let slice = match random_banner.as_mut() {
                        None => {
                            let pos = &BANNER[connection.bytes as usize % BANNER.len()..];
                            &pos[..=pos.iter().position(|b| *b == b'\n').unwrap_or(pos.len() - 1)]
                        }
                        Some(rng) => rng.next_line(&mut line_buf, max_line_length),
                    };
                    match connection.sock.try_write(slice) {
                        Ok(n) => {
                            bytes += n as u64;
                            connection.bytes += n as u64;
                            connection.failed = 0;
                            true
                        },
                        Err(ref e) if e.kind() == std::io::ErrorKind::Interrupted => { true },
                        Err(mut e) => {
                            if e.kind() == std::io::ErrorKind::WouldBlock {
                                connection.failed += 1;
                                if delay * (connection.failed as u32) < timeout {
                                    return true;
                                }
                                e = std::io::Error::new(std::io::ErrorKind::Other, "Timed Out");
                            }
                            num_clients -= 1;
                            info!(
                                "disconnect, peer: {}, duration: {:.2?}, bytes: {}, error: \"{}\", clients: {}",
                                connection.peer,
                                connection.start.elapsed(startup),
                                connection.bytes,
                                e,
                                num_clients
                            );

                            false
                        }
                    }
                });
            }
            Some(client) = listeners.next(), if num_clients < max_clients => {
                match client {
                    Ok(sock) => {
                        let peer = match sock.peer_addr() {
                            Ok(peer) => peer,
                            Err(e) => {
                                warn!("reject, peer: unknown, error: {:?}", e);
                                continue;
                            }
                        };
                        num_clients += 1;
                        total_clients += 1;

                        let connection = Connection {
                            sock,
                            peer: peer.into(),
                            start: startup.into(),
                            bytes: 0,
                            failed: 0,
                        };
                        info!("connect, peer: {}, clients: {}", connection.peer, num_clients);
                        slots[last_tick].push(connection);
                    }
                    Err(err) => match err.kind() {
                        std::io::ErrorKind::ConnectionRefused
                        | std::io::ErrorKind::ConnectionAborted
                        | std::io::ErrorKind::ConnectionReset => (),
                        _ => {
                            let wait = Duration::from_millis(100);
                            warn!("accept, err: {}, wait: {:?}", err, wait);
                            sleep(wait).await;
                        }
                    },
                }
            }
        }
    }
}

fn signal_stream() -> impl futures::Stream<Item = &'static str> + 'static {
    #[cfg(not(unix))]
    {
        let sig = async_stream::stream! {
            let _ = tokio::signal::ctrl_c().await;
            yield "INT";
        };
        sig.boxed()
    }

    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};

        fn unix_signal_stream(kind: SignalKind, tag: &str) -> impl futures::Stream<Item = &str> {
            async_stream::stream! {
                let mut sig = signal(kind).unwrap();

                while let Some(()) = sig.recv().await {
                    yield tag;
                }
            }
        }

        futures::stream::select_all(vec![
            #[cfg(any(target_os = "freebsd", target_os = "openbsd", target_os = "netbsd"))]
            unix_signal_stream(SignalKind::info(), "INFO").boxed(),
            unix_signal_stream(SignalKind::hangup(), "HUP").boxed(),
            unix_signal_stream(SignalKind::user_defined1(), "USR1").boxed(),
            unix_signal_stream(SignalKind::terminate(), "TERM").boxed(),
            unix_signal_stream(SignalKind::interrupt(), "INT").boxed(),
        ])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_banner_defaults_and_options() {
        let def = Config::try_parse_from(["tarssh"]).unwrap();
        assert_eq!(def.banner, BannerMode::Yon);
        assert_eq!(def.max_line_length, 32);

        let min =
            Config::try_parse_from(["tarssh", "--banner", "random", "--max-line-length", "3"])
                .unwrap();
        assert_eq!(min.banner, BannerMode::Random);
        assert_eq!(min.max_line_length, 3);

        let max =
            Config::try_parse_from(["tarssh", "--banner", "random", "--max-line-length", "255"])
                .unwrap();
        assert_eq!(max.banner, BannerMode::Random);
        assert_eq!(max.max_line_length, 255);
    }

    #[test]
    fn cli_rejects_out_of_range_max_line_length() {
        for bad in ["0", "2", "256", "999"] {
            let err = Config::try_parse_from(["tarssh", "--max-line-length", bad]).unwrap_err();
            let msg = err.to_string();
            assert!(
                msg.contains("3..=255"),
                "expected range error for {}, got: {}",
                bad,
                msg
            );
        }
    }
}
