use std::fs;
use std::io;
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use tokio::net::unix::UCred;
use tokio::net::{UnixListener, UnixStream};
use wisp_client::link as client;
use wisp_protocol::{link, valid_id};

const PRIVATE: &str = ".host-";
const PROBES: usize = 20;
const PROBE_PAUSE: Duration = Duration::from_millis(10);

static NEXT: AtomicU64 = AtomicU64::new(0);

pub struct Socket {
    pub(crate) listener: UnixListener,
    path: PathBuf,
    data: PathBuf,
}

pub async fn bind(data: &Path) -> io::Result<Socket> {
    let dir = link::run_dir(data);
    link::private_dir(&dir)?;
    for entry in fs::read_dir(&dir)? {
        let entry = entry?;
        if !entry.file_name().to_string_lossy().starts_with(PRIVATE)
            || !entry.file_type()?.is_socket()
        {
            continue;
        }
        if dead(&entry.path()).await {
            fs::remove_file(entry.path())?;
        }
    }
    let path = dir.join(format!(
        "{PRIVATE}{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    Socket::at(data, path)
}

impl Socket {
    pub(crate) fn at(data: &Path, path: PathBuf) -> io::Result<Self> {
        let listener = UnixListener::bind(&path)?;
        let socket = Self {
            listener,
            path,
            data: data.to_owned(),
        };
        fs::set_permissions(socket.path(), fs::Permissions::from_mode(0o600))?;
        Ok(socket)
    }

    pub fn publish(&mut self, session: &str) -> io::Result<()> {
        if !valid_id(session) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                wisp_protocol::INVALID_SESSION_ID,
            ));
        }
        let path = link::socket(&self.data, session);
        fs::rename(&self.path, &path)?;
        self.path = path;
        Ok(())
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for Socket {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

pub(crate) async fn dead(path: &Path) -> bool {
    matches!(tokio::time::timeout(Duration::from_millis(100), client::dial(path)).await,
        Ok(Err(error)) if error.is_gone())
}

pub fn same_user(stream: &UnixStream) -> io::Result<()> {
    if stream.peer_cred()?.uid() == rustix::process::getuid().as_raw() {
        Ok(())
    } else {
        Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "a different user cannot open this chat",
        ))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Admission {
    Checked,
    Unchecked,
}

pub fn admit(stream: &UnixStream, window: bool) -> io::Result<Admission> {
    same_user(stream)?;
    admit_pid(peer_pid(stream)?, std::process::id(), window)
}

pub(crate) fn peer_pid(stream: &UnixStream) -> io::Result<Option<u32>> {
    Ok(pid_of(&stream.peer_cred()?))
}

fn pid_of(cred: &UCred) -> Option<u32> {
    cred.pid().and_then(|pid| u32::try_from(pid).ok())
}

pub async fn host_pid(path: &Path) -> Option<u32> {
    for _ in 0..PROBES {
        if let Some(pid) = listener_pid(path) {
            return Some(pid);
        }
        tokio::time::sleep(PROBE_PAUSE).await;
    }
    None
}

fn listener_pid(path: &Path) -> Option<u32> {
    use rustix::io::{FdFlags, fcntl_setfd, ioctl_fionbio};
    use rustix::net::{AddressFamily, SocketAddrUnix, SocketType, connect, socket};
    let fd = socket(AddressFamily::UNIX, SocketType::STREAM, None).ok()?;
    fcntl_setfd(&fd, FdFlags::CLOEXEC).ok()?;
    ioctl_fionbio(&fd, true).ok()?;
    connect(&fd, &SocketAddrUnix::new(path).ok()?).ok()?;
    let cred = UnixStream::from_std(fd.into()).ok()?.peer_cred().ok()?;
    let own = std::process::id();
    pid_of(&cred)
        .filter(|&pid| cred.uid() == rustix::process::getuid().as_raw() && pid > 1 && pid != own)
}

pub fn runs_inside(stream: &UnixStream) -> bool {
    peer_pid(stream)
        .ok()
        .flatten()
        .is_some_and(|host| descendant(std::process::id(), host) == Some(true))
}

fn admit_pid(pid: Option<u32>, host: u32, window: bool) -> io::Result<Admission> {
    let descended = pid.and_then(|pid| descendant(pid, host));
    let job = pid.is_some_and(|pid| {
        pid != host && crate::daemon::pid_in_job(pid) && descendant(host, pid) != Some(true)
    });
    if job || descended == Some(true) || (descended.is_none() && window) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "this process cannot open this chat",
        ));
    }
    Ok(if descended.is_some() {
        Admission::Checked
    } else {
        Admission::Unchecked
    })
}

#[cfg(target_os = "linux")]
fn descendant(mut pid: u32, ancestor: u32) -> Option<bool> {
    if pid == ancestor {
        return Some(false);
    }
    while pid > 1 {
        let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        let after = stat.rsplit_once(')')?.1;
        let parent = after.split_whitespace().nth(1)?.parse::<u32>().ok()?;
        if parent == ancestor {
            return Some(true);
        }
        if parent == pid {
            return None;
        }
        pid = parent;
    }
    Some(false)
}

#[cfg(not(target_os = "linux"))]
fn descendant(_pid: u32, _ancestor: u32) -> Option<bool> {
    None
}

#[cfg(test)]
mod tests;
