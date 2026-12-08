use std::ffi::OsString;
use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::process::ExitCode;

const CHUNK: usize = 8192;

pub(crate) fn relay(socket: Option<OsString>) -> ExitCode {
    let Some(Ok(stream)) = socket.map(UnixStream::connect) else {
        return ExitCode::FAILURE;
    };
    match carry(stream) {
        Ok(()) => ExitCode::SUCCESS,
        Err(_) => ExitCode::FAILURE,
    }
}

fn carry(mut stream: UnixStream) -> io::Result<()> {
    let mut to_socket = stream.try_clone()?;
    std::thread::Builder::new()
        .name("wisp-tools-relay".into())
        .spawn(move || {
            let _ = pass(&mut io::stdin().lock(), &mut to_socket);
            let _ = to_socket.shutdown(Shutdown::Write);
        })?;
    pass(&mut stream, &mut io::stdout().lock())
}

fn pass(from: &mut impl Read, to: &mut impl Write) -> io::Result<()> {
    let mut buffer = [0; CHUNK];
    loop {
        let read = match from.read(&mut buffer) {
            Ok(0) => return Ok(()),
            Ok(read) => read,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };
        to.write_all(&buffer[..read])?;
        to.flush()?;
    }
}
