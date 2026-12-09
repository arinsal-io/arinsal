//! Child processes of tests, above all of a test process that hosts the in-process node.
//!
//! Once that node boots, SIGCHLD is ignored as in erts (sys.c `erts_sys_unix_later_init`): the
//! kernel reaps an exited child itself, so the test process can no longer wait for a child's exit
//! status. erts never waits for its children either: `erl_child_setup` is their parent, reaps
//! them and sends each exit status to beam over its pipe. A child spawned here gets the same
//! structure: the spawned process forks before its exec and stays behind as the reaper, the
//! program's real parent, and the exit status comes over a pipe, before and after the node boots.

#[allow(unsafe_code)]
mod raw;

use rustix::event::{PollFd, PollFlags, poll};
use rustix::process::{Pid, Signal, kill_process};
use std::io::{self, PipeReader, Read};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd};
use std::os::unix::process::ExitStatusExt as _;
use std::path::PathBuf;
use std::process::{
    Child, ChildStderr, ChildStdin, ChildStdout, Command, ExitStatus, Output, Stdio,
};
use std::sync::OnceLock;
use std::thread;
use std::time::{Duration, Instant};

/// `Command` calls whose child is waited for through its reaper.
pub trait CommandExt {
    /// `Command::spawn` under a reaper. The pre-exec fork stays registered on the `Command`:
    /// spawn each `Command` once.
    fn spawn_reaped(&mut self) -> io::Result<ReapedChild>;
    /// `Command::output` through the reaper: stdin is null and stdout and stderr are captured.
    fn output_polled(&mut self) -> io::Result<Output>;
    /// `Command::status` through the reaper.
    fn status_polled(&mut self) -> io::Result<ExitStatus>;
}

impl CommandExt for Command {
    fn spawn_reaped(&mut self) -> io::Result<ReapedChild> {
        let (mut status, write) = io::pipe()?;
        raw::reap_through_fork(self, write.as_raw_fd());
        let mut reaper = self.spawn()?;
        drop(write);
        let mut pid = [0u8; 4];
        status.read_exact(&mut pid).map_err(|error| {
            io::Error::new(error.kind(), format!("reaper sent no pid: {error}"))
        })?;
        Ok(ReapedChild {
            stdin: reaper.stdin.take(),
            stdout: reaper.stdout.take(),
            stderr: reaper.stderr.take(),
            pid: i32::from_ne_bytes(pid),
            reaper,
            status_pipe: status,
            status: None,
        })
    }

    fn output_polled(&mut self) -> io::Result<Output> {
        self.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn_reaped()?
            .wait_with_output_polled()
    }

    fn status_polled(&mut self) -> io::Result<ExitStatus> {
        self.spawn_reaped()?.wait_polled()
    }
}

/// A running program and its reaper, as `std::process::Child` for the program.
pub struct ReapedChild {
    /// The program's stdin, when piped.
    pub stdin: Option<ChildStdin>,
    /// The program's stdout, when piped.
    pub stdout: Option<ChildStdout>,
    /// The program's stderr, when piped.
    pub stderr: Option<ChildStderr>,
    pid: i32,
    reaper: Child,
    status_pipe: PipeReader,
    status: Option<ExitStatus>,
}

impl ReapedChild {
    /// The program's OS pid.
    pub fn id(&self) -> u32 {
        self.pid as u32
    }

    /// `Child::kill`: SIGKILL to the program unless its status already arrived.
    pub fn kill(&mut self) -> io::Result<()> {
        if self.try_wait()?.is_some() {
            return Ok(());
        }
        let pid = Pid::from_raw(self.pid).ok_or_else(|| io::Error::other("reaper sent pid 0"))?;
        Ok(kill_process(pid, Signal::KILL)?)
    }

    /// `Child::try_wait`: the exit status if the reaper has sent it.
    pub fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        self.wait_for(Duration::ZERO)
    }

    /// The exit status if the reaper sends it within `limit`.
    fn wait_for(&mut self, limit: Duration) -> io::Result<Option<ExitStatus>> {
        if self.status.is_some() {
            return Ok(self.status);
        }
        let deadline = Instant::now() + limit;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let timeout = rustix::event::Timespec::try_from(left).map_err(io::Error::other)?;
            let mut fds = [PollFd::new(&self.status_pipe, PollFlags::IN)];
            match poll(&mut fds, Some(&timeout)) {
                Ok(0) if left.is_zero() => return Ok(None),
                Ok(0) | Err(rustix::io::Errno::INTR) => {}
                Ok(_) => return self.read_status().map(Some),
                Err(error) => return Err(error.into()),
            }
        }
    }

    /// Block until the reaper sends the exit status.
    fn read_status(&mut self) -> io::Result<ExitStatus> {
        if let Some(status) = self.status {
            return Ok(status);
        }
        let mut raw = [0u8; 4];
        self.status_pipe.read_exact(&mut raw).map_err(|error| {
            io::Error::new(error.kind(), format!("reaper sent no exit status: {error}"))
        })?;
        let status = ExitStatus::from_raw(i32::from_ne_bytes(raw));
        self.status = Some(status);
        self.reap_reaper()?;
        Ok(status)
    }

    /// The reaper exits right after it sends the status. Before the node boots it stays a zombie
    /// of the test process until waited for; after, the kernel reaps it (ECHILD). Its own status
    /// carries nothing.
    fn reap_reaper(&mut self) -> io::Result<()> {
        loop {
            match self.reaper.try_wait() {
                Ok(Some(_)) => return Ok(()),
                Ok(None) => thread::sleep(Duration::from_millis(1)),
                Err(error)
                    if error.raw_os_error() == Some(rustix::io::Errno::CHILD.raw_os_error()) =>
                {
                    return Ok(());
                }
                Err(error) => return Err(error),
            }
        }
    }
}

/// `Child` waits of a `ReapedChild`.
pub trait ChildExt {
    /// `Child::wait`: the program's exit status as its reaper sends it.
    fn wait_polled(&mut self) -> io::Result<ExitStatus>;
    /// `Child::wait_with_output`.
    fn wait_with_output_polled(self) -> io::Result<Output>;
    /// `wait_polled` that gives up after `limit`: `Ok(None)` when the program still runs.
    fn wait_timeout_polled(&mut self, limit: Duration) -> io::Result<Option<ExitStatus>>;
}

impl ChildExt for ReapedChild {
    fn wait_polled(&mut self) -> io::Result<ExitStatus> {
        self.read_status()
    }

    fn wait_with_output_polled(mut self) -> io::Result<Output> {
        drop(self.stdin.take());
        let (stdout, stderr) = read2(self.stdout.take(), self.stderr.take())?;
        let status = self.wait_polled()?;
        Ok(Output {
            status,
            stdout,
            stderr,
        })
    }

    fn wait_timeout_polled(&mut self, limit: Duration) -> io::Result<Option<ExitStatus>> {
        self.wait_for(limit)
    }
}

/// Installed OTP root directory of the reference release, as `code:root_dir()` reports it.
///
/// `ARINSAL_OTP_ROOT` wins when it names a directory; otherwise the `erl` on `PATH` is asked.
/// The value is resolved once per process.
pub fn otp_root() -> Option<PathBuf> {
    static ROOT: OnceLock<Option<PathBuf>> = OnceLock::new();
    ROOT.get_or_init(resolve_otp_root).clone()
}

fn resolve_otp_root() -> Option<PathBuf> {
    if let Some(root) = std::env::var_os("ARINSAL_OTP_ROOT") {
        let root = PathBuf::from(root);
        if root.is_dir() {
            return Some(root);
        }
    }
    let output = Command::new("erl")
        .args([
            "-noshell",
            "-eval",
            "io:format(\"~s\",[code:root_dir()]),halt().",
        ])
        .env("ERL_AFLAGS", "")
        .env("ERL_FLAGS", "")
        .env("ERL_ZFLAGS", "")
        .output_polled()
        .ok()?;
    let root = PathBuf::from(String::from_utf8(output.stdout).ok()?);
    (output.status.success() && root.is_dir()).then_some(root)
}

/// `Command::new("timeout")`: add coreutils `timeout` options, the duration, the program and its
/// arguments as usual. macOS has no `timeout`, so there the same arguments go to a `perl` port of
/// it: `-s`/`--signal`, `-k`/`--kill-after`, `--preserve-status` and `--foreground`, exit status
/// 124 on a timeout and the command's own process group unless `--foreground`.
pub fn timeout() -> Command {
    // By absolute path: some tests give the command a PATH of their own, which `Command` would
    // search instead of this process's.
    #[cfg(target_os = "linux")]
    {
        let program = std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
            .map(|directory| directory.join("timeout"))
            .find(|candidate| candidate.is_file())
            .unwrap_or_else(|| "timeout".into());
        Command::new(program)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let mut command = Command::new("/usr/bin/perl");
        command.args(["-e", TIMEOUT_PL, "--"]);
        command
    }
}

/// coreutils `timeout` (src/timeout.c) for systems without it. The test process ignores SIGCHLD
/// and the ignored disposition is inherited, so it restores the default first: its own
/// `waitpid` must see the command exit.
#[cfg(not(target_os = "linux"))]
const TIMEOUT_PL: &str = r#"
use strict;
use Config;
use POSIX ();
use Time::HiRes ();
$SIG{CHLD} = 'DEFAULT';
my ($signal, $kill_after, $preserve, $foreground) = ('TERM', undef, 0, 0);
while (@ARGV && $ARGV[0] =~ /^-/) {
    my $option = shift @ARGV;
    last if $option eq '--';
    if    ($option eq '-s' || $option eq '--signal')     { $signal = shift @ARGV }
    elsif ($option =~ /^--signal=(.+)$/)                 { $signal = $1 }
    elsif ($option =~ /^-s(.+)$/)                        { $signal = $1 }
    elsif ($option eq '-k' || $option eq '--kill-after') { $kill_after = shift @ARGV }
    elsif ($option =~ /^--kill-after=(.+)$/)             { $kill_after = $1 }
    elsif ($option =~ /^-k(.+)$/)                        { $kill_after = $1 }
    elsif ($option eq '--preserve-status')               { $preserve = 1 }
    elsif ($option eq '--foreground')                    { $foreground = 1 }
    else { print STDERR "timeout: unsupported option $option\n"; exit 125 }
}
sub seconds {
    my ($text) = @_;
    my ($value, $unit) = (defined $text ? $text : '') =~ /^(\d+(?:\.\d*)?)([smhd]?)$/
        or do { print STDERR "timeout: invalid duration\n"; exit 125 };
    return $value * { '' => 1, s => 1, m => 60, h => 3600, d => 86400 }->{$unit};
}
my $duration = seconds(shift @ARGV);
defined $kill_after and $kill_after = seconds($kill_after);
$signal =~ s/^SIG//;
POSIX::setpgid(0, 0) unless $foreground;
my $pid = fork();
defined $pid or do { print STDERR "timeout: fork: $!\n"; exit 125 };
if ($pid == 0) {
    exec { $ARGV[0] } @ARGV;
    POSIX::_exit($!{ENOENT} ? 127 : 126);
}
my $target = $foreground ? $pid : -$$;
my $timed_out = 0;
$SIG{ALRM} = sub {
    if ($timed_out) {
        kill 'KILL', $target;
        return;
    }
    $timed_out = 1;
    $SIG{$signal} = 'IGNORE' unless $foreground || $signal eq 'KILL' || $signal eq '9';
    kill $signal, $target;
    kill 'CONT', $target unless $signal eq 'KILL' || $signal eq '9';
    Time::HiRes::alarm($kill_after) if defined $kill_after;
};
Time::HiRes::alarm($duration) if $duration > 0;
my $reaped;
do { $reaped = waitpid($pid, 0) } while ($reaped == -1 && $!{EINTR});
my $status = $?;
exit 124 if $timed_out && !$preserve;
if ($status & 127) {
    my $number = $status & 127;
    my $name = (split ' ', $Config{sig_name})[$number];
    $SIG{$name} = 'DEFAULT';
    kill $number, $$;
    exit 128 + $number;
}
exit($status >> 8);
"#;

/// Read both pipes to EOF on the calling thread, as std's `Child::wait_with_output` does
/// (library/std/src/sys/pal/unix/pipe.rs `read2`): reader threads would exit inside the test
/// process, and glibc hands their cached stacks to the next thread the in-process node creates,
/// so a node thread would not get the stack size `ethr_thr_create` asked for.
fn read2(
    stdout: Option<ChildStdout>,
    stderr: Option<ChildStderr>,
) -> io::Result<(Vec<u8>, Vec<u8>)> {
    let mut pipes: [Option<Box<dyn ReadFd>>; 2] = [
        stdout.map(|pipe| Box::new(pipe) as Box<dyn ReadFd>),
        stderr.map(|pipe| Box::new(pipe) as Box<dyn ReadFd>),
    ];
    let mut output = [Vec::new(), Vec::new()];
    let mut buffer = [0u8; 8192];
    loop {
        let open: Vec<usize> = (0..2).filter(|&ix| pipes[ix].is_some()).collect();
        if open.is_empty() {
            return Ok(output.into());
        }
        let mut fds: Vec<PollFd<'_>> = open
            .iter()
            .filter_map(|&ix| pipes[ix].as_ref())
            .map(|pipe| PollFd::from_borrowed_fd(pipe.fd(), PollFlags::IN))
            .collect();
        match poll(&mut fds, None) {
            Ok(_) | Err(rustix::io::Errno::INTR) => {}
            Err(error) => return Err(error.into()),
        }
        let ready: Vec<bool> = fds.iter().map(|fd| !fd.revents().is_empty()).collect();
        drop(fds);
        for (ix, _) in open.into_iter().zip(ready).filter(|&(_, ready)| ready) {
            let Some(pipe) = pipes[ix].as_mut() else {
                continue;
            };
            match pipe.read(&mut buffer) {
                Ok(0) => pipes[ix] = None,
                Ok(n) => output[ix].extend_from_slice(&buffer[..n]),
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => return Err(error),
            }
        }
    }
}

/// A child's output pipe: readable, and pollable through its descriptor.
trait ReadFd: Read {
    fn fd(&self) -> BorrowedFd<'_>;
}

impl<T: Read + AsFd> ReadFd for T {
    fn fd(&self) -> BorrowedFd<'_> {
        self.as_fd()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::process::CommandExt as _;

    fn sh(script: &str) -> Command {
        let mut command = Command::new("/bin/sh");
        command.args(["-c", script]);
        command
    }

    fn exit_status_and_output() {
        let output = sh("echo out; echo err >&2; exit 3")
            .output_polled()
            .unwrap();
        assert_eq!(output.status.code(), Some(3));
        assert_eq!(output.stdout, b"out\n");
        assert_eq!(output.stderr, b"err\n");
        let status = sh("kill -TERM $$").status_polled().unwrap();
        assert_eq!(status.signal(), Some(libc::SIGTERM));
    }

    fn kill_and_timeouts() {
        let mut child = sh("exec sleep 30").spawn_reaped().unwrap();
        assert_eq!(child.try_wait().unwrap(), None);
        assert_eq!(
            child
                .wait_timeout_polled(Duration::from_millis(20))
                .unwrap(),
            None
        );
        child.kill().unwrap();
        assert_eq!(child.wait_polled().unwrap().signal(), Some(libc::SIGKILL));
        assert_eq!(
            child.try_wait().unwrap().unwrap().signal(),
            Some(libc::SIGKILL)
        );
        child.kill().unwrap();
    }

    #[test]
    fn status_before_the_node_ignores_sigchld() {
        exit_status_and_output();
        kill_and_timeouts();
        let error = Command::new("/nonexistent/program")
            .output_polled()
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
    }

    #[test]
    fn status_after_the_node_ignores_sigchld() {
        raw::ignore_sigchld();
        exit_status_and_output();
        kill_and_timeouts();
        // The program itself gets the default disposition and can wait for its own children.
        let output = sh("sh -c 'exit 7'; echo $?").output_polled().unwrap();
        assert_eq!(output.stdout, b"7\n");
    }

    #[test]
    fn process_group_is_the_programs() {
        raw::ignore_sigchld();
        let mut child = sh("exec sleep 30").process_group(0).spawn_reaped().unwrap();
        let group = format!("-{}", child.id());
        let status = Command::new("kill")
            .args(["-KILL", "--", &group])
            .status_polled()
            .unwrap();
        assert!(status.success());
        assert_eq!(child.wait_polled().unwrap().signal(), Some(libc::SIGKILL));
    }

    #[test]
    fn id_is_the_program_pid() {
        let child = sh("echo $$").stdout(Stdio::piped()).spawn_reaped().unwrap();
        let pid = child.id();
        let output = child.wait_with_output_polled().unwrap();
        assert_eq!(
            String::from_utf8(output.stdout).unwrap().trim(),
            pid.to_string()
        );
    }
}
