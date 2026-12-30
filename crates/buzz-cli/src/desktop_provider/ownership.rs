use super::{ProviderError, QUICK_TIMEOUT};
#[cfg(test)]
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpStream;

/// A scan of the process table can be slow on a busy machine.
const SAME_USER_TIMEOUT: Duration = Duration::from_secs(5);
const SAME_USER_RETRY_DELAY: Duration = Duration::from_millis(50);

// ---------------------------------------------------------------------------
// Same-user check
// ---------------------------------------------------------------------------

/// Connect to the provider port. With `check`, confirm by numeric user ID that
/// a process of this user holds the server side of this very connection, and
/// refuse to use the connection otherwise.
pub(super) async fn connect(port: u16, check: bool) -> Result<TcpStream, ProviderError> {
    let stream = tokio::time::timeout(QUICK_TIMEOUT, TcpStream::connect(("127.0.0.1", port)))
        .await
        .map_err(|_| ProviderError::Transport("connection timed out".into()))?
        .map_err(|e| ProviderError::Transport(format!("not reachable: {}", e.kind())))?;
    if check {
        let local = stream
            .local_addr()
            .map_err(|_| ProviderError::Transport("no local address".into()))?
            .port();
        #[cfg(test)]
        if crate::desktop_provider::tests::SAME_USER_HANGS
            .try_with(|_| ())
            .is_ok()
        {
            return Err(ProviderError::Unconfirmed);
        }
        confirm_same_user(|| server_side_uid(port, local)).await?;
    }
    Ok(stream)
}

/// The accepted socket may not be observable yet. Retry only missing proof,
/// on the same open connection and within one deadline; errors and wrong UIDs are final.
async fn confirm_same_user<F>(mut owner: impl FnMut() -> F) -> Result<(), ProviderError>
where
    F: std::future::Future<Output = Result<Option<u32>, ()>>,
{
    let deadline = tokio::time::Instant::now() + SAME_USER_TIMEOUT;
    let proof = async {
        loop {
            if tokio::time::Instant::now() >= deadline {
                return Err(ProviderError::Unconfirmed);
            }
            let found = owner().await;
            if tokio::time::Instant::now() >= deadline {
                return Err(ProviderError::Unconfirmed);
            }
            match found {
                Ok(Some(uid)) if uid == current_uid() => return Ok(()),
                Ok(None) => tokio::time::sleep(SAME_USER_RETRY_DELAY).await,
                _ => return Err(ProviderError::OtherUser),
            }
        }
    };
    tokio::time::timeout_at(deadline, proof)
        .await
        .unwrap_or(Err(ProviderError::Unconfirmed))
}

pub(super) fn current_uid() -> u32 {
    #[cfg(test)]
    if let Ok(uid) = crate::desktop_provider::tests::CALLER_UID.try_with(|uid| *uid) {
        return uid;
    }
    // SAFETY: getuid has no preconditions and cannot fail.
    unsafe { libc::getuid() }
}

/// The owner UID of the socket `127.0.0.1:server -> 127.0.0.1:client`.
async fn server_side_uid(server: u16, client: u16) -> Result<Option<u32>, ()> {
    #[cfg(test)]
    if let Ok(lookup) = tests::OWNER_LOOKUP.try_with(Arc::clone) {
        return lookup(server, client).await;
    }
    platform_server_side_uid(server, client).await
}

#[cfg(target_os = "linux")]
async fn platform_server_side_uid(server: u16, client: u16) -> Result<Option<u32>, ()> {
    let table = tokio::fs::read_to_string("/proc/net/tcp")
        .await
        .map_err(|_| ())?;
    Ok(proc_net_tcp_uid(&table, server, client))
}

#[cfg(any(target_os = "linux", test))]
pub(super) fn proc_net_tcp_uid(table: &str, server: u16, client: u16) -> Option<u32> {
    let local = format!("0100007F:{server:04X}");
    let remote = format!("0100007F:{client:04X}");
    table.lines().skip(1).find_map(|line| {
        let cols: Vec<&str> = line.split_whitespace().collect();
        if cols.get(1) != Some(&local.as_str()) || cols.get(2) != Some(&remote.as_str()) {
            return None;
        }
        // An unaccepted, SYN_RECV, or TIME_WAIT socket is listed with inode 0
        // and UID 0. That is missing proof, not another user: the caller retries
        // until the desktop accepts and the real owner appears.
        if cols.get(9) == Some(&"0") {
            return None;
        }
        cols.get(7)?.parse().ok()
    })
}

/// macOS: the process table, read through libproc. This is the source `lsof`
/// reads, without the cost of a process that lists every file of every
/// process.
#[cfg(target_os = "macos")]
async fn platform_server_side_uid(server: u16, client: u16) -> Result<Option<u32>, ()> {
    // A blocking task cannot be aborted. When the proof times out or its
    // caller is cancelled, this future is dropped, and the guard stops the
    // scan at the next process.
    let stop = darwin::StopOnDrop::default();
    let flag = stop.flag();
    tokio::task::spawn_blocking(move || darwin::server_side_uid(server, client, &flag))
        .await
        .map_err(|_| ())?
}

/// No other platform has a way to prove the server side, so nothing is sent.
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
async fn platform_server_side_uid(_: u16, _: u16) -> Result<Option<u32>, ()> {
    Err(())
}

#[cfg(target_os = "macos")]
mod darwin {
    use libc::{c_int, proc_fdinfo};
    use std::mem::size_of;
    use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
    use std::sync::Arc;

    // `struct socket_fdinfo` (sys/proc_info.h): its size, and the offsets of
    // the fields that identify a TCP connection. The libc crate does not
    // define this struct.
    pub(super) const SOCKET_FDINFO_SIZE: usize = 792;
    pub(super) const SOI_KIND: usize = 256;
    pub(super) const INSI_FPORT: usize = 264;
    pub(super) const INSI_LPORT: usize = 268;
    pub(super) const INSI_VFLAG: usize = 288;
    pub(super) const INSI_FADDR4: usize = 308;
    pub(super) const INSI_LADDR4: usize = 324;
    const PROC_PIDFDSOCKETINFO: c_int = 3;
    pub(super) const SOCKINFO_TCP: i32 = 2;
    pub(super) const INI_IPV4: u8 = 1;
    const LOOPBACK: [u8; 4] = [127, 0, 0, 1];

    /// The process that held the server side of the last proven connection.
    /// It is only where the search starts: each connection is proven by the
    /// socket table of the process that holds it.
    pub(super) static LAST_HOLDER: AtomicI32 = AtomicI32::new(0);

    /// Sets its flag when it is dropped.
    #[derive(Default)]
    pub(super) struct StopOnDrop(Arc<AtomicBool>);

    impl StopOnDrop {
        pub(super) fn flag(&self) -> Arc<AtomicBool> {
            Arc::clone(&self.0)
        }
    }

    impl Drop for StopOnDrop {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Relaxed);
        }
    }

    /// The UID of a process that holds the socket
    /// `127.0.0.1:server -> 127.0.0.1:client`. When `stop` is set, the scan
    /// ends with an error before the next process.
    pub(super) fn server_side_uid(
        server: u16,
        client: u16,
        stop: &AtomicBool,
    ) -> Result<Option<u32>, ()> {
        scan(stop, all_pids, |pid| holder_uid(pid, server, client))
    }

    /// The search order and cancellation of `server_side_uid`, over any list
    /// of processes and any per-process check.
    pub(super) fn scan(
        stop: &AtomicBool,
        pids: impl FnOnce() -> Result<Vec<c_int>, ()>,
        mut holder: impl FnMut(c_int) -> Option<u32>,
    ) -> Result<Option<u32>, ()> {
        let stopped = || {
            if stop.load(Ordering::Relaxed) {
                Err(())
            } else {
                Ok(())
            }
        };
        stopped()?;
        let hint = LAST_HOLDER.load(Ordering::Relaxed);
        if hint > 0 {
            if let Some(uid) = holder(hint) {
                return Ok(Some(uid));
            }
        }
        for pid in pids()? {
            stopped()?;
            if pid == hint {
                continue;
            }
            if let Some(uid) = holder(pid) {
                LAST_HOLDER.store(pid, Ordering::Relaxed);
                return Ok(Some(uid));
            }
        }
        Ok(None)
    }

    fn all_pids() -> Result<Vec<c_int>, ()> {
        // SAFETY: a null buffer of size 0 only asks for the count.
        let count = unsafe { libc::proc_listallpids(std::ptr::null_mut(), 0) };
        // libproc returns 0 on failure, and a success lists at least this process.
        if count <= 0 {
            return Err(());
        }
        let mut room = count as usize + 64;
        // A list that fills the buffer may have lost processes started
        // meanwhile, so it is read again with more room.
        for _ in 0..4 {
            let mut pids: Vec<c_int> = vec![0; room];
            let bytes = c_int::try_from(room * size_of::<c_int>()).map_err(|_| ())?;
            // SAFETY: `pids` holds `bytes` bytes.
            let listed = unsafe { libc::proc_listallpids(pids.as_mut_ptr().cast(), bytes) };
            let listed = usize::try_from(listed).map_err(|_| ())?;
            if listed == 0 {
                return Err(());
            }
            if listed < room {
                pids.truncate(listed);
                return Ok(pids);
            }
            room *= 2;
        }
        Err(())
    }

    /// The UID of `pid` if it holds the socket. A process that cannot be
    /// read, for example another user's or one that exited, holds nothing.
    fn holder_uid(pid: c_int, server: u16, client: u16) -> Option<u32> {
        let holds = sockets(pid)?.into_iter().any(|fd| {
            let mut info = [0u8; SOCKET_FDINFO_SIZE];
            // SAFETY: `info` holds `SOCKET_FDINFO_SIZE` bytes, the size of
            // `struct socket_fdinfo`.
            let read = unsafe {
                libc::proc_pidfdinfo(
                    pid,
                    fd,
                    PROC_PIDFDSOCKETINFO,
                    info.as_mut_ptr().cast(),
                    SOCKET_FDINFO_SIZE as c_int,
                )
            };
            usize::try_from(read) == Ok(SOCKET_FDINFO_SIZE) && is_server_side(&info, server, client)
        });
        holds.then(|| uid(pid)).flatten()
    }

    /// The socket descriptors of `pid`.
    fn sockets(pid: c_int) -> Option<Vec<c_int>> {
        const ENTRY: usize = size_of::<proc_fdinfo>();
        // SAFETY: a null buffer of size 0 only asks for the size.
        let size =
            unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDLISTFDS, 0, std::ptr::null_mut(), 0) };
        // A process this user cannot read reports no descriptors.
        let count = usize::try_from(size).ok()? / ENTRY;
        if count == 0 {
            return None;
        }
        let mut fds = vec![
            proc_fdinfo {
                proc_fd: 0,
                proc_fdtype: 0
            };
            count
        ];
        let bytes = c_int::try_from(fds.len() * ENTRY).ok()?;
        // SAFETY: `fds` holds `bytes` bytes.
        let size = unsafe {
            libc::proc_pidinfo(
                pid,
                libc::PROC_PIDLISTFDS,
                0,
                fds.as_mut_ptr().cast(),
                bytes,
            )
        };
        fds.truncate(usize::try_from(size).ok()? / ENTRY);
        Some(
            fds.into_iter()
                .filter(|fd| fd.proc_fdtype == libc::PROX_FDTYPE_SOCKET as u32)
                .map(|fd| fd.proc_fd)
                .collect(),
        )
    }

    fn uid(pid: c_int) -> Option<u32> {
        const SIZE: usize = size_of::<libc::proc_bsdinfo>();
        // SAFETY: `proc_bsdinfo` is plain integers and byte arrays, for which
        // all zeros is a valid value.
        let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
        // SAFETY: `info` holds `SIZE` bytes, the size of `struct proc_bsdinfo`.
        let read = unsafe {
            libc::proc_pidinfo(
                pid,
                libc::PROC_PIDTBSDINFO,
                0,
                (&raw mut info).cast(),
                SIZE as c_int,
            )
        };
        (usize::try_from(read) == Ok(SIZE)).then_some(info.pbi_uid)
    }

    /// Whether `info`, a `struct socket_fdinfo`, is the server side of the
    /// IPv4 TCP connection `127.0.0.1:server -> 127.0.0.1:client`.
    pub(super) fn is_server_side(
        info: &[u8; SOCKET_FDINFO_SIZE],
        server: u16,
        client: u16,
    ) -> bool {
        // Ports are stored in network byte order in the low half of an int.
        let port = |at| u16::from_be(i32::from_ne_bytes(word(info, at)) as u16);
        i32::from_ne_bytes(word(info, SOI_KIND)) == SOCKINFO_TCP
            && info[INSI_VFLAG] & INI_IPV4 != 0
            && word(info, INSI_LADDR4) == LOOPBACK
            && word(info, INSI_FADDR4) == LOOPBACK
            && port(INSI_LPORT) == server
            && port(INSI_FPORT) == client
    }

    fn word(bytes: &[u8], at: usize) -> [u8; 4] {
        let mut word = [0; 4];
        word.copy_from_slice(&bytes[at..at + 4]);
        word
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::desktop_provider::{call, Endpoint};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    type OwnerFuture =
        std::pin::Pin<Box<dyn std::future::Future<Output = Result<Option<u32>, ()>> + Send>>;
    type OwnerLookup = Arc<dyn Fn(u16, u16) -> OwnerFuture + Send + Sync>;
    tokio::task_local! {
        pub(super) static OWNER_LOOKUP: OwnerLookup;
    }

    #[tokio::test(start_paused = true)]
    async fn missing_proof_shares_one_deadline_and_errors_are_final() {
        let started = tokio::time::Instant::now();
        let mut attempts = 0;
        let result = confirm_same_user(|| {
            attempts += 1;
            std::future::ready(Ok(None))
        })
        .await;
        assert!(matches!(result, Err(ProviderError::Unconfirmed)));
        assert_eq!(started.elapsed(), SAME_USER_TIMEOUT);
        assert!(attempts > 1 && attempts <= 101);

        for answer in [Ok(Some(current_uid().wrapping_add(1))), Err(())] {
            let mut attempts = 0;
            let result = confirm_same_user(|| {
                attempts += 1;
                std::future::ready(answer)
            })
            .await;
            assert!(matches!(result, Err(ProviderError::OtherUser)));
            assert_eq!(attempts, 1);
        }

        let result = confirm_same_user(|| async {
            tokio::time::sleep(SAME_USER_TIMEOUT).await;
            Ok(Some(current_uid()))
        })
        .await;
        assert!(
            matches!(result, Err(ProviderError::Unconfirmed)),
            "proof at the deadline is too late"
        );

        assert!(confirm_same_user(|| async {
            tokio::time::sleep(Duration::from_secs(4)).await;
            Ok(Some(current_uid()))
        })
        .await
        .is_ok());
    }

    #[tokio::test]
    async fn delayed_socket_proof_gates_the_production_request_on_the_same_connection() {
        for answer in [
            Ok(Some(current_uid())),
            Ok(Some(current_uid().wrapping_add(1))),
            Err(()),
            Ok(None),
        ] {
            let listener = Arc::new(tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap());
            let port = listener.local_addr().unwrap().port();
            let accepted = Arc::new(tokio::sync::Mutex::new(None::<TcpStream>));
            let proven = Arc::new(tokio::sync::Notify::new());
            let attempts = Arc::new(AtomicUsize::new(0));
            let lookup = {
                let (accepted, proven, attempts) =
                    (accepted.clone(), proven.clone(), attempts.clone());
                Arc::new(move |server, client| {
                    let (listener, accepted, proven, attempts) = (
                        listener.clone(),
                        accepted.clone(),
                        proven.clone(),
                        attempts.clone(),
                    );
                    Box::pin(async move {
                        let mut slot = accepted.lock().await;
                        if slot.is_none() {
                            *slot = Some(listener.accept().await.unwrap().0);
                        }
                        let stream = slot.as_ref().unwrap();
                        assert_eq!(
                            (server, client),
                            (
                                stream.local_addr().unwrap().port(),
                                stream.peer_addr().unwrap().port()
                            )
                        );
                        let mut byte = [0];
                        assert_eq!(
                            stream.try_read(&mut byte).unwrap_err().kind(),
                            std::io::ErrorKind::WouldBlock,
                            "no header, token or provider payload may precede proof"
                        );
                        if attempts.fetch_add(1, Ordering::SeqCst) < 2 {
                            Ok(None)
                        } else {
                            if answer == Ok(Some(current_uid())) {
                                proven.notify_one();
                            }
                            answer
                        }
                    }) as OwnerFuture
                }) as OwnerLookup
            };
            let responder = if answer == Ok(Some(current_uid())) {
                let (accepted, proven) = (accepted.clone(), proven.clone());
                Some(tokio::spawn(async move {
                    proven.notified().await;
                    let mut stream = accepted.lock().await.take().unwrap();
                    let mut request = Vec::new();
                    let body_at = loop {
                        let mut byte = [0];
                        stream.read_exact(&mut byte).await.unwrap();
                        request.push(byte[0]);
                        if request.ends_with(b"\r\n\r\n") {
                            break request.len();
                        }
                        assert!(request.len() < 4096);
                    };
                    let header = String::from_utf8(request.clone()).unwrap();
                    assert!(header.contains("Authorization: Bearer test-key-do-not-use\r\n")); // sadscan:disable np.http.2
                    let length: usize = header
                        .lines()
                        .find_map(|line| line.strip_prefix("Content-Length: "))
                        .unwrap()
                        .parse()
                        .unwrap();
                    assert!(length < 4096);
                    request.resize(body_at + length, 0);
                    stream.read_exact(&mut request[body_at..]).await.unwrap();
                    let body: serde_json::Value =
                        serde_json::from_slice(&request[body_at..]).unwrap();
                    assert_eq!(body["params"], serde_json::json!(["synthetic-payload"]));
                    let response =
                        serde_json::json!({"id": body["id"], "result": "ok"}).to_string();
                    stream
                        .write_all(
                            format!(
                                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{response}",
                                response.len()
                            )
                            .as_bytes(),
                        )
                        .await
                        .unwrap();
                }))
            } else {
                None
            };
            let endpoint = Endpoint::parse(&format!("http://127.0.0.1:{port}/rpc")).unwrap();
            let result = OWNER_LOOKUP
                .scope(
                    lookup,
                    call(
                        &endpoint,
                        Some("test-key-do-not-use"),
                        true,
                        "nip44_encrypt",
                        &["synthetic-payload".into()],
                    ),
                )
                .await;
            if answer == Ok(None) {
                assert!(attempts.load(Ordering::SeqCst) > 3);
            } else {
                assert_eq!(attempts.load(Ordering::SeqCst), 3);
            }
            if let Some(responder) = responder {
                assert_eq!(result.unwrap(), "ok");
                responder.await.unwrap();
            } else {
                if answer == Ok(None) {
                    assert!(matches!(result, Err(ProviderError::Unconfirmed)));
                } else {
                    assert!(matches!(result, Err(ProviderError::OtherUser)));
                }
                let mut bytes = Vec::new();
                accepted
                    .lock()
                    .await
                    .as_mut()
                    .unwrap()
                    .read_to_end(&mut bytes)
                    .await
                    .unwrap();
                assert!(bytes.is_empty());
            }
        }
    }

    #[tokio::test]
    async fn proof_timeout_and_cancellation_close_the_socket() {
        for cancel in [false, true] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let endpoint = Endpoint::parse(&format!(
                "http://127.0.0.1:{}/rpc",
                listener.local_addr().unwrap().port()
            ))
            .unwrap();
            let asked = Arc::new(tokio::sync::Notify::new());
            let lookup = {
                let asked = asked.clone();
                Arc::new(move |_, _| {
                    asked.notify_one();
                    Box::pin(std::future::pending()) as OwnerFuture
                }) as OwnerLookup
            };
            let request = tokio::spawn(OWNER_LOOKUP.scope(lookup, async move {
                call(
                    &endpoint,
                    Some("test-key-do-not-use"),
                    true,
                    "nip44_encrypt",
                    &["synthetic-payload".into()],
                )
                .await
            }));
            let (mut stream, _) = listener.accept().await.unwrap();
            tokio::time::timeout(Duration::from_secs(2), asked.notified())
                .await
                .unwrap();
            if cancel {
                request.abort();
                assert!(request.await.unwrap_err().is_cancelled());
            } else {
                let result = tokio::time::timeout(Duration::from_secs(7), request)
                    .await
                    .unwrap()
                    .unwrap();
                assert!(matches!(result, Err(ProviderError::Unconfirmed)));
            }
            let mut bytes = Vec::new();
            tokio::time::timeout(Duration::from_secs(1), stream.read_to_end(&mut bytes))
                .await
                .unwrap()
                .unwrap();
            assert!(
                bytes.is_empty(),
                "no bytes before failed or cancelled proof"
            );
        }
    }

    /// The real lookup finds this process on the server side of a real
    /// connection, from a misleading start, and only while it holds it.
    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn libproc_finds_the_process_on_the_server_side() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let server = listener.local_addr().unwrap().port();
        let stream = TcpStream::connect(("127.0.0.1", server)).await.unwrap();
        let client = stream.local_addr().unwrap().port();
        let (accepted, _) = listener.accept().await.unwrap();
        let me = std::process::id() as i32;
        let lookup = move |server, client| {
            tokio::task::spawn_blocking(move || {
                darwin::server_side_uid(server, client, &AtomicBool::new(false))
            })
        };

        // pid 1 holds no such socket, so the search goes on to this process.
        darwin::LAST_HOLDER.store(1, Ordering::Relaxed);
        assert_eq!(
            lookup(server, client).await.unwrap(),
            Ok(Some(current_uid()))
        );
        assert_eq!(darwin::LAST_HOLDER.load(Ordering::Relaxed), me);
        assert_eq!(
            lookup(server, client).await.unwrap(),
            Ok(Some(current_uid()))
        );
        assert_eq!(
            lookup(server, client.wrapping_add(1)).await.unwrap(),
            Ok(None)
        );

        // The holder found last is searched again, not trusted.
        drop((stream, accepted));
        assert_eq!(lookup(server, client).await.unwrap(), Ok(None));
    }

    /// A dropped lookup stops its scan, so a proof that times out or is
    /// cancelled leaves no scan behind.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_dropped_lookup_stops_the_scan() {
        let stop = darwin::StopOnDrop::default();
        let flag = stop.flag();
        assert!(!flag.load(Ordering::Relaxed));
        drop(stop);
        assert!(flag.load(Ordering::Relaxed));
        assert_eq!(darwin::server_side_uid(1, 2, &flag), Err(()));
    }

    /// A scan already under way stops at the next process once its flag is
    /// set, rather than finishing the table.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_running_scan_stops_before_the_next_process() {
        use std::sync::atomic::AtomicBool;
        darwin::LAST_HOLDER.store(0, Ordering::Relaxed);
        let stop = AtomicBool::new(false);
        let visited = AtomicUsize::new(0);
        let scanned = darwin::scan(
            &stop,
            || Ok(vec![10, 11, 12, 13]),
            |_| {
                visited.fetch_add(1, Ordering::Relaxed);
                stop.store(true, Ordering::Relaxed);
                None
            },
        );
        assert_eq!(scanned, Err(()));
        assert_eq!(visited.load(Ordering::Relaxed), 1);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn socket_info_matches_only_this_loopback_server_side() {
        use darwin::*;
        let info =
            |kind: i32, vflag: u8, local: [u8; 4], foreign: [u8; 4], lport: u16, fport: u16| {
                let mut info = [0u8; SOCKET_FDINFO_SIZE];
                info[SOI_KIND..SOI_KIND + 4].copy_from_slice(&kind.to_ne_bytes());
                info[INSI_VFLAG] = vflag;
                info[INSI_LADDR4..INSI_LADDR4 + 4].copy_from_slice(&local);
                info[INSI_FADDR4..INSI_FADDR4 + 4].copy_from_slice(&foreign);
                for (at, port) in [(INSI_LPORT, lport), (INSI_FPORT, fport)] {
                    info[at..at + 4].copy_from_slice(&i32::from(port.to_be()).to_ne_bytes());
                }
                info
            };
        let loopback = [127, 0, 0, 1];
        assert!(is_server_side(
            &info(SOCKINFO_TCP, INI_IPV4, loopback, loopback, 4100, 50000),
            4100,
            50000
        ));
        for other in [
            info(SOCKINFO_TCP, INI_IPV4, loopback, loopback, 50000, 4100),
            info(SOCKINFO_TCP, INI_IPV4, loopback, loopback, 4100, 50001),
            info(SOCKINFO_TCP, INI_IPV4, [10, 0, 0, 1], loopback, 4100, 50000),
            info(SOCKINFO_TCP, INI_IPV4, loopback, [10, 0, 0, 1], 4100, 50000),
            info(SOCKINFO_TCP, 2, loopback, loopback, 4100, 50000),
            info(1, INI_IPV4, loopback, loopback, 4100, 50000),
        ] {
            assert!(!is_server_side(&other, 4100, 50000));
        }
    }
}
