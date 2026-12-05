use std::collections::VecDeque;
use std::net::SocketAddr;
use std::time::{Duration, Instant};

use clap::Parser;
use futures::stream::{self, SelectAll, StreamExt};
use log::LevelFilter;
use log::{debug, error, info, warn};
use tokio::net::{TcpSocket, TcpStream};
use tokio::time::{sleep, sleep_until, Instant as TokioInstant};
use tokio_stream::wrappers::TcpListenerStream;

mod elapsed;
#[cfg(all(target_os = "linux", feature = "sandbox"))]
mod linux_sandbox;
mod peer_addr;
mod random_banner;
#[cfg(test)]
mod retain_unordered;

use crate::elapsed::Elapsed;
use crate::peer_addr::PeerAddr;
use crate::random_banner::{
    RandomBanner, DEFAULT_MAX_LINE_LENGTH, MAX_LINE_LENGTH, MIN_LINE_LENGTH,
};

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

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
enum LogFormat {
    /// Default human-readable tarssh log format
    Text,
    /// Endlessh-style key=value log lines
    Kv,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CloseReason {
    Eof,
    Timeout,
    Error,
    Shutdown,
}

impl std::fmt::Display for CloseReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CloseReason::Eof => f.write_str("eof"),
            CloseReason::Timeout => f.write_str("timeout"),
            CloseReason::Error => f.write_str("error"),
            CloseReason::Shutdown => f.write_str("shutdown"),
        }
    }
}

fn close_reason_from_io_error(err: &std::io::Error) -> CloseReason {
    match err.kind() {
        std::io::ErrorKind::BrokenPipe
        | std::io::ErrorKind::ConnectionReset
        | std::io::ErrorKind::ConnectionAborted
        | std::io::ErrorKind::UnexpectedEof
        | std::io::ErrorKind::NotConnected => CloseReason::Eof,
        _ => CloseReason::Error,
    }
}

fn format_kv_start(
    servers: usize,
    max_clients: usize,
    delay_ms: u64,
    timeout_s: u64,
    banner: BannerMode,
    max_line_length: u8,
) -> String {
    format!(
        "START servers={} max_clients={} delay_ms={} timeout={} banner={} max_line_length={}",
        servers, max_clients, delay_ms, timeout_s, banner, max_line_length
    )
}

fn format_text_connect(peer: PeerAddr, local: PeerAddr, clients: usize) -> String {
    format!(
        "connect, peer: {}, local: {}, clients: {}",
        peer, local, clients
    )
}

fn format_text_disconnect(
    peer: PeerAddr,
    local: PeerAddr,
    duration: Duration,
    bytes: u64,
    error: &std::io::Error,
    clients: usize,
) -> String {
    format!(
        "disconnect, peer: {}, local: {}, duration: {:.2?}, bytes: {}, error: \"{}\", clients: {}",
        peer, local, duration, bytes, error, clients
    )
}

fn format_kv_accept(peer: PeerAddr, local: PeerAddr, clients: usize, max_clients: usize) -> String {
    let addr = SocketAddr::from(peer);
    let laddr = SocketAddr::from(local);
    format!(
        "ACCEPT host={} port={} laddr={} lport={} n={}/{}",
        addr.ip(),
        addr.port(),
        laddr.ip(),
        laddr.port(),
        clients,
        max_clients
    )
}

fn format_kv_close(
    peer: PeerAddr,
    local: PeerAddr,
    duration: Duration,
    bytes: u64,
    reason: CloseReason,
) -> String {
    let addr = SocketAddr::from(peer);
    let laddr = SocketAddr::from(local);
    format!(
        "CLOSE host={} port={} laddr={} lport={} time={:.3} bytes={} reason={}",
        addr.ip(),
        addr.port(),
        laddr.ip(),
        laddr.port(),
        duration.as_secs_f64(),
        bytes,
        reason
    )
}

fn format_kv_stats(clients: usize, total: u64, bytes: u64, uptime: Duration) -> String {
    format!(
        "STATS clients={} total={} bytes={} uptime={}",
        clients,
        total,
        bytes,
        uptime.as_secs()
    )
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
    /// Milliseconds between responses (100..=600000, conflicts with --delay)
    #[arg(
        long = "delay-ms",
        value_parser = clap::value_parser!(u32).range(100..=600_000),
        conflicts_with = "delay"
    )]
    delay_ms: Option<u32>,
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
    /// Log format (text: upstream default; kv: endlessh-style key=value lines)
    #[arg(long = "log-format", value_enum, default_value = "text")]
    log_format: LogFormat,
    /// Linux sandbox (Landlock + seccomp), applied after the listeners are open
    #[cfg(all(target_os = "linux", feature = "sandbox"))]
    #[arg(long = "linux-sandbox", value_enum, default_value = "strict")]
    linux_sandbox: linux_sandbox::Mode,
    #[cfg(all(unix, feature = "drop_privs"))]
    #[command(flatten)]
    #[cfg(all(unix, feature = "drop_privs"))]
    privdrop: PrivDropConfig,
}

impl Config {
    fn delay_ms(&self) -> u64 {
        match self.delay_ms {
            Some(ms) => u64::from(ms),
            None => u64::from(u16::from(self.delay)) * 1000,
        }
    }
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
    sock: TcpStream,            // 24b
    peer: PeerAddr,             // 18b, down from 32b
    local: PeerAddr,            // 18b, listener/socket local addr
    start: Elapsed,             // 4b, a decisecond duration since the daemon epoch, down from 16b
    bytes: u64,                 // 8b, bytes written
    failed: u16,                // 2b, writes failed on WOULDBLOCK
    next_due: TokioInstant,     // next scheduled write time
    pending: Option<Box<[u8]>>, // unsent remainder of a partial random-banner write
}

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
fn activated_listeners(log_format: LogFormat) -> Option<Vec<TcpListenerStream>> {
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
        match log_format {
            LogFormat::Text => info!("listen, addr: {}, activated: true", addr),
            LogFormat::Kv => debug!(
                "LISTEN host={} port={} activated=true",
                addr.ip(),
                addr.port()
            ),
        }
        out.push(TcpListenerStream::new(l));
    }
    Some(out)
}

#[cfg(not(unix))]
fn activated_listeners(_log_format: LogFormat) -> Option<Vec<TcpListenerStream>> {
    None
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let opt = Config::parse();

    let max_clients = u32::from(opt.max_clients) as usize;
    let delay_ms = opt.delay_ms();
    let delay = Duration::from_millis(delay_ms);
    let timeout = Duration::from_secs(opt.timeout as u64);
    let max_line_length = opt.max_line_length;
    let log_format = opt.log_format;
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

    match log_format {
        LogFormat::Text => info!(
            "init, pid: {}, version: {}",
            std::process::id(),
            env!("CARGO_PKG_VERSION")
        ),
        LogFormat::Kv => debug!(
            "INIT pid={} version={}",
            std::process::id(),
            env!("CARGO_PKG_VERSION")
        ),
    }

    let startup = Instant::now();

    // Seed before privdrop and Landlock (Landlock forbids opening files afterwards).
    let mut random_banner = match opt.banner {
        BannerMode::Yon => None,
        BannerMode::Random => Some(RandomBanner::from_os_seed()),
    };

    let mut listeners = if let Some(l) = activated_listeners(log_format) {
        l.into_iter().collect::<SelectAll<_>>()
    } else {
        stream::iter(opt.listen.iter())
            .then(|addr| async move {
                match listen_socket(*addr).await {
                    Ok(listener) => {
                        match log_format {
                            LogFormat::Text => info!("listen, addr: {}", addr),
                            LogFormat::Kv => {
                                debug!("LISTEN host={} port={}", addr.ip(), addr.port())
                            }
                        }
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
                if log_format == LogFormat::Text {
                    info!("privdrop, chroot: {}", path.display());
                }
                pd = pd.chroot(path);
            }

            if let Some(user) = opt.privdrop.user {
                if log_format == LogFormat::Text {
                    info!("privdrop, user: {}", user.to_string_lossy());
                }
                pd = pd.user(user);
            }

            if let Some(group) = opt.privdrop.group {
                if log_format == LogFormat::Text {
                    info!("privdrop, group: {}", group.to_string_lossy());
                }
                pd = pd.group(group);
            }

            pd.apply()
                .unwrap_or_else(|err| errx(exitcode::OSERR, format!("privdrop, error: {}", err)));

            match log_format {
                LogFormat::Text => info!("privdrop, enabled: true"),
                LogFormat::Kv => debug!("PRIVDROP enabled=true"),
            }
        } else {
            match log_format {
                LogFormat::Text => info!("privdrop, enabled: false"),
                LogFormat::Kv => debug!("PRIVDROP enabled=false"),
            }
        }
    }

    #[cfg(all(unix, not(target_os = "linux"), feature = "sandbox"))]
    {
        let sandboxed = Sandbox::new().sandbox_this_process().is_ok();
        match log_format {
            LogFormat::Text => info!("sandbox, enabled: {}", sandboxed),
            LogFormat::Kv => debug!("SANDBOX enabled={}", sandboxed),
        }
    }

    #[cfg(all(target_os = "linux", feature = "sandbox"))]
    match linux_sandbox::apply(opt.linux_sandbox) {
        Ok(summary) => match log_format {
            LogFormat::Text => info!("sandbox, {}", summary),
            LogFormat::Kv => debug!("SANDBOX mode={:?}", opt.linux_sandbox),
        },
        Err(e) => errx(exitcode::OSERR, format!("sandbox, error: {}", e)),
    }

    match log_format {
        LogFormat::Text => info!(
            "start, servers: {}, max_clients: {}, delay: {}ms, timeout: {}s, banner: {}, max_line_length: {}",
            listeners.len(),
            opt.max_clients,
            delay_ms,
            timeout.as_secs(),
            opt.banner,
            opt.max_line_length
        ),
        LogFormat::Kv => info!(
            "{}",
            format_kv_start(
                listeners.len(),
                max_clients,
                delay_ms,
                timeout.as_secs(),
                opt.banner,
                opt.max_line_length
            )
        ),
    }

    let mut num_clients = 0;
    let mut total_clients: u64 = 0;
    let mut bytes: u64 = 0;
    let mut line_buf = [0u8; MAX_LINE_LENGTH as usize];

    // Because every connection shares the same fixed `delay`, a FIFO VecDeque
    // stays sorted by `next_due` by induction: no empty slots, no busy loops,
    // and zero idle timer wakeups when no clients are connected.
    let mut queue: VecDeque<Connection> = VecDeque::new();
    let mut signals = signal_stream();

    loop {
        let next_due = queue.front().map(|c| c.next_due);
        tokio::select! {
            Some(signal) = signals.next() => {
                let action = match signal {
                    "INFO" | "HUP" | "USR1" => "info",
                    _ => "shutdown",
                };
                match log_format {
                    LogFormat::Text => info!(
                        "{}, pid: {}, signal: {}, uptime: {:.2?}, clients: {}, total: {}, bytes: {}",
                        action,
                        std::process::id(),
                        signal,
                        startup.elapsed(),
                        num_clients,
                        total_clients,
                        bytes
                    ),
                    LogFormat::Kv => {
                        if action != "info" {
                            while let Some(connection) = queue.pop_front() {
                                num_clients -= 1;
                                info!(
                                    "{}",
                                    format_kv_close(
                                        connection.peer,
                                        connection.local,
                                        connection.start.elapsed(startup),
                                        connection.bytes,
                                        CloseReason::Shutdown
                                    )
                                );
                            }
                        }
                        info!(
                            "{}",
                            format_kv_stats(num_clients, total_clients, bytes, startup.elapsed())
                        );
                    }
                }
                if action != "info" {
                    break;
                }
            }
            () = async {
                match next_due {
                    Some(when) => sleep_until(when).await,
                    None => std::future::pending::<()>().await,
                }
            } => {
                let now = TokioInstant::now();
                while queue.front().is_some_and(|c| c.next_due <= now) {
                    let mut connection = queue.pop_front().unwrap();
                    let write_res = match random_banner.as_mut() {
                        None => {
                            let pos = &BANNER[connection.bytes as usize % BANNER.len()..];
                            let slice = &pos[..=pos
                                .iter()
                                .position(|b| *b == b'\n')
                                .unwrap_or(pos.len() - 1)];
                            connection.sock.try_write(slice)
                        }
                        Some(rng) => {
                            let sock = &connection.sock;
                            random_banner::write_step(
                                rng,
                                &mut connection.pending,
                                &mut line_buf,
                                max_line_length,
                                |slice| sock.try_write(slice),
                            )
                        }
                    };
                    let keep = match write_res {
                        Ok(n) => {
                            bytes += n as u64;
                            connection.bytes += n as u64;
                            connection.failed = 0;
                            true
                        }
                        Err(ref e) if e.kind() == std::io::ErrorKind::Interrupted => true,
                        Err(mut e) => {
                            let reason = if e.kind() == std::io::ErrorKind::WouldBlock {
                                connection.failed = connection.failed.saturating_add(1);
                                if delay * (connection.failed as u32) < timeout {
                                    None
                                } else {
                                    e = std::io::Error::new(
                                        std::io::ErrorKind::Other,
                                        "Timed Out",
                                    );
                                    Some(CloseReason::Timeout)
                                }
                            } else {
                                Some(close_reason_from_io_error(&e))
                            };
                            if let Some(reason) = reason {
                                num_clients -= 1;
                                match log_format {
                                    LogFormat::Text => info!(
                                        "{}",
                                        format_text_disconnect(
                                            connection.peer,
                                            connection.local,
                                            connection.start.elapsed(startup),
                                            connection.bytes,
                                            &e,
                                            num_clients
                                        )
                                    ),
                                    LogFormat::Kv => info!(
                                        "{}",
                                        format_kv_close(
                                            connection.peer,
                                            connection.local,
                                            connection.start.elapsed(startup),
                                            connection.bytes,
                                            reason
                                        )
                                    ),
                                }
                                false
                            } else {
                                true
                            }
                        }
                    };
                    if keep {
                        connection.next_due = now + delay;
                        queue.push_back(connection);
                    }
                }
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
                        let local = match sock.local_addr() {
                            Ok(local) => local,
                            Err(e) => {
                                warn!("reject, peer: {}, local: unknown, error: {:?}", peer, e);
                                continue;
                            }
                        };
                        num_clients += 1;
                        total_clients += 1;

                        let connection = Connection {
                            sock,
                            peer: peer.into(),
                            local: local.into(),
                            start: startup.into(),
                            bytes: 0,
                            failed: 0,
                            next_due: TokioInstant::now() + delay,
                            pending: None,
                        };
                        match log_format {
                            LogFormat::Text => info!(
                                "{}",
                                format_text_connect(connection.peer, connection.local, num_clients)
                            ),
                            LogFormat::Kv => info!(
                                "{}",
                                format_kv_accept(
                                    connection.peer,
                                    connection.local,
                                    num_clients,
                                    max_clients
                                )
                            ),
                        }
                        queue.push_back(connection);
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

    #[test]
    fn cli_delay_ms_validation_and_conflict() {
        let def = Config::try_parse_from(["tarssh"]).unwrap();
        assert_eq!(def.delay_ms(), 10_000);

        let sec = Config::try_parse_from(["tarssh", "-d", "5"]).unwrap();
        assert_eq!(sec.delay_ms(), 5_000);

        let ms = Config::try_parse_from(["tarssh", "--delay-ms", "500"]).unwrap();
        assert_eq!(ms.delay_ms(), 500);

        let min = Config::try_parse_from(["tarssh", "--delay-ms", "100"]).unwrap();
        assert_eq!(min.delay_ms(), 100);

        let max = Config::try_parse_from(["tarssh", "--delay-ms", "600000"]).unwrap();
        assert_eq!(max.delay_ms(), 600_000);

        // Out of range rejected
        for bad in ["0", "99", "600001"] {
            let err = Config::try_parse_from(["tarssh", "--delay-ms", bad]).unwrap_err();
            assert!(
                err.to_string().contains("100..=600000"),
                "expected range error for {}, got: {}",
                bad,
                err
            );
        }

        // Mutually exclusive with -d / --delay
        assert!(Config::try_parse_from(["tarssh", "-d", "5", "--delay-ms", "500"]).is_err());
        assert!(Config::try_parse_from(["tarssh", "--delay", "5", "--delay-ms", "500"]).is_err());
    }

    fn parse_kv_line(line: &str) -> (&str, std::collections::BTreeMap<&str, &str>) {
        let mut parts = line.split(' ');
        let event = parts.next().expect("empty kv line");
        assert!(
            !event.is_empty() && event.chars().all(|c| c.is_ascii_uppercase()),
            "invalid event tag: {:?}",
            event
        );
        let mut map = std::collections::BTreeMap::new();
        for tok in parts {
            assert!(!tok.is_empty(), "extra space in kv line: {:?}", line);
            let (k, v) = tok
                .split_once('=')
                .unwrap_or_else(|| panic!("token missing '=': {:?}", tok));
            assert!(!k.is_empty() && !v.is_empty(), "empty key/val: {:?}", tok);
            assert!(!v.contains('='), "value contains '=': {:?}", tok);
            assert!(
                !v.chars().any(char::is_whitespace),
                "value contains whitespace: {:?}",
                tok
            );
            assert!(
                !v.contains('[') && !v.contains(']'),
                "value contains brackets: {:?}",
                tok
            );
            assert!(map.insert(k, v).is_none(), "duplicate key: {:?}", k);
        }
        assert!(!map.is_empty(), "kv line has no pairs: {:?}", line);
        (event, map)
    }

    #[test]
    fn cli_log_format_defaults_and_kv() {
        let def = Config::try_parse_from(["tarssh"]).unwrap();
        assert_eq!(def.log_format, LogFormat::Text);

        let kv = Config::try_parse_from(["tarssh", "--log-format", "kv"]).unwrap();
        assert_eq!(kv.log_format, LogFormat::Kv);
    }

    #[test]
    fn kv_lines_parse_into_clean_key_value_pairs() {
        let start = format_kv_start(2, 4096, 500, 30, BannerMode::Random, 32);
        let (ev, m) = parse_kv_line(&start);
        assert_eq!(ev, "START");
        assert_eq!(m["servers"], "2");
        assert_eq!(m["max_clients"], "4096");
        assert_eq!(m["delay_ms"], "500");
        assert_eq!(m["timeout"], "30");
        assert_eq!(m["banner"], "random");
        assert_eq!(m["max_line_length"], "32");

        let v4: SocketAddr = "198.51.100.219:54321".parse().unwrap();
        let local_v4: SocketAddr = "198.51.100.220:2222".parse().unwrap();
        let acc4 = format_kv_accept(PeerAddr::from(v4), PeerAddr::from(local_v4), 3, 4096);
        let (ev, m) = parse_kv_line(&acc4);
        assert_eq!(ev, "ACCEPT");
        assert_eq!(m["host"], "198.51.100.219");
        assert_eq!(m["port"], "54321");
        assert_eq!(m["laddr"], "198.51.100.220");
        assert_eq!(m["lport"], "2222");
        assert!(!m.contains_key("local"));
        assert_eq!(m["n"], "3/4096");

        let v6: SocketAddr = "[2001:db8::1]:42424".parse().unwrap();
        let local_v6: SocketAddr = "[::1]:2301".parse().unwrap();
        let acc6 = format_kv_accept(PeerAddr::from(v6), PeerAddr::from(local_v6), 1, 1024);
        let (ev, m) = parse_kv_line(&acc6);
        assert_eq!(ev, "ACCEPT");
        assert_eq!(m["host"], "2001:db8::1");
        assert_eq!(m["port"], "42424");
        assert_eq!(m["laddr"], "::1");
        assert_eq!(m["lport"], "2301");
        assert!(!m.contains_key("local"));
        assert_eq!(m["n"], "1/1024");

        for (reason, expected) in [
            (CloseReason::Eof, "eof"),
            (CloseReason::Timeout, "timeout"),
            (CloseReason::Error, "error"),
            (CloseReason::Shutdown, "shutdown"),
        ] {
            let line = format_kv_close(
                PeerAddr::from(v6),
                PeerAddr::from(local_v6),
                Duration::from_millis(4125),
                182,
                reason,
            );
            let (ev, m) = parse_kv_line(&line);
            assert_eq!(ev, "CLOSE");
            assert_eq!(m["host"], "2001:db8::1");
            assert_eq!(m["port"], "42424");
            assert_eq!(m["laddr"], "::1");
            assert_eq!(m["lport"], "2301");
            assert!(!m.contains_key("local"));
            assert_eq!(m["time"], "4.125");
            assert_eq!(m["bytes"], "182");
            assert_eq!(m["reason"], expected);
        }

        let close4 = format_kv_close(
            PeerAddr::from(v4),
            PeerAddr::from(local_v4),
            Duration::from_millis(1500),
            64,
            CloseReason::Eof,
        );
        let (ev, m) = parse_kv_line(&close4);
        assert_eq!(ev, "CLOSE");
        assert_eq!(m["host"], "198.51.100.219");
        assert_eq!(m["port"], "54321");
        assert_eq!(m["laddr"], "198.51.100.220");
        assert_eq!(m["lport"], "2222");
        assert_eq!(m["time"], "1.500");
        assert_eq!(m["bytes"], "64");
        assert_eq!(m["reason"], "eof");

        let stats = format_kv_stats(2, 10, 999, Duration::from_millis(65_432));
        let (ev, m) = parse_kv_line(&stats);
        assert_eq!(ev, "STATS");
        assert_eq!(m["clients"], "2");
        assert_eq!(m["total"], "10");
        assert_eq!(m["bytes"], "999");
        assert_eq!(m["uptime"], "65");
    }

    #[test]
    fn text_lines_include_local_addr_v4_and_v6() {
        let v4: SocketAddr = "198.51.100.219:54321".parse().unwrap();
        let local_v4: SocketAddr = "198.51.100.220:2222".parse().unwrap();
        let err = std::io::Error::new(std::io::ErrorKind::BrokenPipe, "broken pipe");

        let conn4 = format_text_connect(PeerAddr::from(v4), PeerAddr::from(local_v4), 1);
        assert_eq!(
            conn4,
            "connect, peer: 198.51.100.219:54321, local: 198.51.100.220:2222, clients: 1"
        );
        let disc4 = format_text_disconnect(
            PeerAddr::from(v4),
            PeerAddr::from(local_v4),
            Duration::from_secs(2),
            32,
            &err,
            0,
        );
        assert!(
            disc4.starts_with(
                "disconnect, peer: 198.51.100.219:54321, local: 198.51.100.220:2222, duration: "
            ),
            "unexpected disconnect text: {}",
            disc4
        );

        let v6: SocketAddr = "[2001:db8::1]:42424".parse().unwrap();
        let local_v6: SocketAddr = "[::1]:2301".parse().unwrap();
        let conn6 = format_text_connect(PeerAddr::from(v6), PeerAddr::from(local_v6), 2);
        assert_eq!(
            conn6,
            "connect, peer: [2001:db8::1]:42424, local: [::1]:2301, clients: 2"
        );
        let disc6 = format_text_disconnect(
            PeerAddr::from(v6),
            PeerAddr::from(local_v6),
            Duration::from_secs(3),
            64,
            &err,
            1,
        );
        assert!(
            disc6.starts_with(
                "disconnect, peer: [2001:db8::1]:42424, local: [::1]:2301, duration: "
            ),
            "unexpected disconnect text: {}",
            disc6
        );
    }
}
